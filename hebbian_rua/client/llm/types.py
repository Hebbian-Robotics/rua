"""The four things that pass between a model and the robot, free of any LLM SDK."""

import json
from collections.abc import Callable
from dataclasses import dataclass, field
from typing import Literal

from pydantic import JsonValue, ValidationError

from hebbian_rua.client.contract.server_api import (
    CommandOutcomeUnknown,
    CommandRefused,
    ExecutionAuthorityLost,
    JobRun,
    JobRunStopped,
    RejectionReason,
    RuntimeFailure,
    UncertainAdmission,
)


@dataclass(frozen=True)
class JobImage:
    """A JPEG with client retrieval timing, rather than synchronized robot state."""

    camera: str
    jpeg: bytes
    retrieved_between_unix_seconds: tuple[float, float]
    elapsed_seconds: float
    boundary: Literal["start", "motion", "step", "end"]


@dataclass
class JobImageHistory:
    """Visual evidence for one model call, including gaps and retention loss."""

    call_id: str
    images: list[JobImage] = field(default_factory=list)
    missed_samples: int = 0
    truncated: bool = False


@dataclass(frozen=True)
class RobotToolSpec:
    """A tool as every function-calling API describes one: a name, a description
    written for the model, and a JSON schema for its arguments."""

    name: str
    description: str
    parameters_schema: dict[str, JsonValue]


@dataclass(frozen=True)
class RobotToolCall:
    """A tool call as the model made it. `arguments` is the parsed JSON object,
    unvalidated: RobotTools.execute validates it."""

    call_id: str
    name: str
    arguments: object


@dataclass(frozen=True)
class ModelContent:
    """Provider-neutral content selected for the model."""

    text: str
    cameras: dict[str, bytes] = field(default_factory=dict)


@dataclass(frozen=True)
class RobotOutput:
    """Server data and context passed through transforms before rendering.

    Payloads stay in original SI units until the final renderer.

    Tool results carry their call and requested images or job history;
    observations carry the selected control group, notes, camera JPEGs and retrieval
    intervals. Formatters must not mutate this data.
    """

    kind: Literal["result", "observation"]
    data: object
    call: RobotToolCall | None = None
    cameras: dict[str, bytes] = field(default_factory=dict)
    selected_control_group: str | None = None
    notes: tuple[str, ...] = ()
    missing_optional_cameras: tuple[str, ...] = ()
    camera_intervals: dict[str, tuple[float, float]] = field(default_factory=dict)
    job_images: JobImageHistory | None = None


type OutputFormatter = Callable[[RobotOutput], ModelContent]


@dataclass(frozen=True)
class RobotToolResult:
    """What to send back to the model for one call. `is_error` marks an outcome
    the model should inspect, including a limited move or a trip;
    `halt` marks a hard fault that powered off the motors, after which a loop
    should stop rather than ask the model again."""

    call: RobotToolCall
    text: str
    is_error: bool
    halt: bool = False
    interrupted: bool = False

    # INVARIANT: Full server payload in original units, or the original error text.
    data: object = field(kw_only=True)
    cameras: dict[str, bytes] = field(default_factory=dict, kw_only=True)
    job_images: JobImageHistory | None = field(default=None, kw_only=True)
    observed_revisions: dict[str, int] | None = field(default=None, kw_only=True)

    @property
    def refusal(self) -> CommandRefused | None:
        """The server confirmed this action was refused before running."""
        if not isinstance(self.data, dict) or self.data.get("status") != "refused":
            return None
        try:
            return CommandRefused.model_validate(self.data)
        except ValidationError:
            return None

    @property
    def needs_fresh_observation(self) -> bool:
        """The server rejected state assumptions from the previous observation."""
        refusal = self.refusal
        return refusal is not None and refusal.reason in {
            RejectionReason.stale_revision,
            RejectionReason.interlocked,
        }

    @property
    def job_run(self) -> JobRun | None:
        """Typed run with step and control group records, when the tool returned a job."""
        if self.call.name != "run_job" or not isinstance(self.data, dict):
            return None
        try:
            return JobRun.model_validate(self.data)
        except ValidationError:
            return None

    @property
    def motion_outcome_uncertain(self) -> bool:
        """Whether an interruption could have left motion unconfirmed."""
        if self.interrupted and self.refusal is None:
            return True
        if self.call.name != "run_job" or not self.is_error or self.refusal is not None:
            return False
        if not isinstance(self.data, dict):
            return False
        job = self.job_run
        if job is None:
            return True
        return (
            isinstance(job.phase, JobRunStopped)
            and isinstance(
                job.phase.failure,
                (UncertainAdmission, RuntimeFailure, ExecutionAuthorityLost),
            )
        ) or any(
            isinstance(control_group.record.phase, CommandOutcomeUnknown)
            for step in job.steps
            for control_group in step
        )

    @property
    def model_data(self) -> object:
        """Parse the formatted model text, independently of the full payload."""
        try:
            return json.loads(self.text)
        except (ValueError, TypeError):
            return self.text


@dataclass(frozen=True)
class RobotObservation:
    """What the model sees: the control groups' state as text and a JPEG per camera."""

    text: str
    cameras: dict[str, bytes] = field(default_factory=dict)
    data: object = field(kw_only=True)
    revisions: dict[str, int] = field(default_factory=dict)
