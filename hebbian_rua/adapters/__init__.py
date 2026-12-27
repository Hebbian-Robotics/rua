"""Adapt one rotary joint group to read-only observation or stepped simulation."""

import math
import os
import socket
import time
from collections.abc import Callable
from contextlib import suppress
from itertools import count
from pathlib import Path
from typing import Never, Self

from pydantic import (
    UUID4,
    BaseModel,
    ConfigDict,
    Field,
    ValidationError,
    model_validator,
)

from hebbian_rua.adapters.contract import (
    EffortUnit,
    ObservationDescription,
    ObservationHello,
    ObservationReadRequest,
    ObservationSample,
)
from hebbian_rua.simulator import PlantConnection, SimStep
from hebbian_rua.simulator import SimState as JointState
from hebbian_rua.simulator.connection import DEFAULT_STEP_TIMEOUT_SECONDS

__all__ = [
    "EffortUnit",
    "JointAdapter",
    "JointState",
    "Observation",
    "SimStep",
    "capture_time_ns",
]

_PROTOCOL_VERSION = 1
_MAX_FRAME_BYTES = 65_536
_PEER_TIMEOUT_SECONDS = 5.0


def capture_time_ns() -> int:
    """Timestamp a new sensor reading on the controller host's monotonic clock."""
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


class Observation(BaseModel):
    """One fresh joint state, timestamped at acquisition."""

    model_config = ConfigDict(extra="forbid", strict=True, frozen=True)

    state: JointState
    captured_monotonic_ns: int = Field(gt=0)
    source_frame_id: UUID4 | None = None


class JointAdapter(BaseModel):
    """One profile group. List joints in profile order, with the jaw separate."""

    model_config = ConfigDict(extra="forbid", frozen=True)

    control_group: str = Field(pattern=r"^[a-zA-Z0-9_-]+$")
    joint_names: tuple[str, ...] = Field(min_length=1)
    effort_unit: EffortUnit
    gripper_joint: str | None = None

    @property
    def driven_joints(self) -> tuple[str, ...]:
        """Names in simulator handshake order."""
        if self.gripper_joint is None:
            return self.joint_names
        return (*self.joint_names, self.gripper_joint)

    @model_validator(mode="after")
    def _validate_names(self) -> Self:
        names = self.driven_joints
        if len(set(names)) != len(names) or any(not name.strip() for name in names):
            raise ValueError("Expected unique nonempty joint names")
        return self

    def _validate_state(self, state: JointState) -> None:
        for vector in (state.positions, state.velocities, state.efforts):
            if len(vector) != len(self.joint_names) or not all(
                map(math.isfinite, vector)
            ):
                raise ValueError(
                    "Expected one finite position, velocity and effort per joint"
                )
        if (state.gripper_angle is None) != (self.gripper_joint is None):
            raise ValueError("Joint state does not match the configured gripper")
        if state.gripper_angle is not None and not math.isfinite(state.gripper_angle):
            raise ValueError("Expected a finite gripper angle")

    def serve_simulation(
        self,
        socket_directory: Path,
        *,
        initial: JointState,
        step: Callable[[SimStep], JointState],
        step_timeout_seconds: float = DEFAULT_STEP_TIMEOUT_SECONDS,
    ) -> Never:
        """Advance one simulator per step. For shared scenes use PlantConnection."""
        self._validate_state(initial)
        with PlantConnection.connect(
            socket_directory,
            self.control_group,
            step_timeout_seconds=step_timeout_seconds,
        ) as plant:
            plant.send_hello(list(self.driven_joints), initial)
            while True:
                state = step(plant.read_step())
                self._validate_state(state)
                plant.send_state(state)

    def serve_observations(
        self, socket_path: Path, *, read: Callable[[], Observation]
    ) -> Never:
        """Serve a local controller, accepting new connections after loss.

        Acquire one new measurement per call within the controller's cycle.
        Sensor errors propagate to the driver process.
        """
        if not socket_path.is_absolute():
            raise ValueError("An observation socket needs an absolute path")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
            listener.bind(str(socket_path))
            bound_socket = socket_path.lstat()
            try:
                socket_path.chmod(0o600)
                listener.listen(1)
                while True:
                    stream, _ = listener.accept()
                    with stream, suppress(_Disconnected):
                        self._serve_controller(stream, read)
            finally:
                # WHY: A replacement driver may already own this path.
                with suppress(FileNotFoundError):
                    if os.path.samestat(bound_socket, socket_path.lstat()):
                        socket_path.unlink()

    def _serve_controller(
        self, stream: socket.socket, read: Callable[[], Observation]
    ) -> None:
        greeting = _receive(stream, ObservationHello)
        if greeting.protocol_version != _PROTOCOL_VERSION:
            raise _Disconnected
        _send(
            stream,
            ObservationDescription(
                protocol_version=greeting.protocol_version,
                connection_id=greeting.connection_id,
                control_group=self.control_group,
                joint_names=list(self.joint_names),
                effort_unit=self.effort_unit,
                has_gripper=self.gripper_joint is not None,
            ),
        )
        for sequence in count(1):
            request = _receive(stream, ObservationReadRequest)
            if (
                request.connection_id != greeting.connection_id
                or request.request_id != sequence
            ):
                raise _Disconnected
            requested_at = capture_time_ns()
            sample = read()
            if not requested_at <= sample.captured_monotonic_ns <= capture_time_ns():
                raise ValueError(
                    "The driver must acquire a new observation on each read"
                )
            self._validate_state(sample.state)
            _send(
                stream,
                ObservationSample(
                    connection_id=request.connection_id,
                    request_id=request.request_id,
                    captured_monotonic_ns=sample.captured_monotonic_ns,
                    source_frame_id=sample.source_frame_id,
                    positions_radians=sample.state.positions,
                    velocities_radians_per_second=sample.state.velocities,
                    efforts=sample.state.efforts,
                    contacts=sample.state.contacts,
                    gripper_radians=sample.state.gripper_angle,
                ),
            )


class _Disconnected(Exception):
    pass


def _receive[Request: BaseModel](
    stream: socket.socket, model: type[Request]
) -> Request:
    deadline = time.monotonic() + _PEER_TIMEOUT_SECONDS
    frame = bytearray()
    while len(frame) < _MAX_FRAME_BYTES:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise _Disconnected
        try:
            stream.settimeout(remaining)
            chunk = stream.recv(_MAX_FRAME_BYTES - len(frame))
        except OSError as error:
            raise _Disconnected from error
        if not chunk:
            raise _Disconnected
        frame.extend(chunk)
        if (newline := chunk.find(b"\n")) >= 0:
            if newline + 1 != len(chunk):
                raise _Disconnected
            try:
                return model.model_validate_json(frame, strict=True)
            except ValidationError as error:
                raise _Disconnected from error
    raise _Disconnected


def _send(
    stream: socket.socket, reply: ObservationDescription | ObservationSample
) -> None:
    frame = reply.model_dump_json(exclude_none=True).encode() + b"\n"
    if len(frame) > _MAX_FRAME_BYTES:
        raise ValueError("Observation reply exceeds the protocol frame limit")
    try:
        stream.settimeout(_PEER_TIMEOUT_SECONDS)
        stream.sendall(frame)
    except OSError as error:
        raise _Disconnected from error
