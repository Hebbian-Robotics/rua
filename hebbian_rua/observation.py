"""Serve measurements to one RUA control group from a separate Unix process."""

import json
import os
import socket
import time
from collections.abc import Callable
from contextlib import suppress
from itertools import count
from pathlib import Path
from typing import Literal, Never
from uuid import UUID

from pydantic import (
    UUID4,
    BaseModel,
    ConfigDict,
    Field,
    ValidationError,
    field_validator,
)

__all__ = ["Observation", "capture_time_ns", "serve_observations"]

_PROTOCOL_VERSION = 1
_MAX_FRAME_BYTES = 65_536
_PEER_TIMEOUT_SECONDS = 5.0
type _EffortUnit = Literal["newton_metres", "percent_of_rated_load"]


def capture_time_ns() -> int:
    """Timestamp a new sensor reading on the controller host's monotonic clock."""
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


class Observation(BaseModel):
    """One fresh sample in profile joint order. Timestamp it at acquisition."""

    model_config = ConfigDict(extra="forbid", strict=True, allow_inf_nan=False)

    captured_monotonic_ns: int = Field(gt=0)
    source_frame_id: UUID4 | None = Field(
        default=None,
        description="A fresh UUID v4 shared only by measurements of the same source frame.",
    )
    positions_radians: list[float]
    velocities_radians_per_second: list[float]
    efforts: list[float]
    gripper_radians: float | None = None


class _Description(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    control_group: str = Field(pattern=r"^[a-zA-Z0-9_-]+$")
    joint_names: list[str] = Field(min_length=1)
    effort_unit: _EffortUnit
    has_gripper: bool

    @field_validator("joint_names")
    @classmethod
    def validate_joint_names(cls, joint_names: list[str]) -> list[str]:
        if len(set(joint_names)) != len(joint_names) or any(
            not name.strip() for name in joint_names
        ):
            raise ValueError("Expected unique nonempty joint names")
        return joint_names

    def validate_observation(self, sample: Observation) -> None:
        vectors = (
            sample.positions_radians,
            sample.velocities_radians_per_second,
            sample.efforts,
        )
        if any(len(vector) != len(self.joint_names) for vector in vectors):
            raise ValueError("Expected one position, velocity and effort per joint")
        if (sample.gripper_radians is not None) != self.has_gripper:
            raise ValueError("Observation does not match the configured gripper")


class _Hello(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    protocol_version: int
    connection_id: UUID


class _ReadRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    connection_id: UUID
    request_id: int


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
                return model.model_validate_json(frame)
            except ValidationError as error:
                raise _Disconnected from error
    raise _Disconnected


def _send(stream: socket.socket, reply: dict[str, object]) -> None:
    frame = json.dumps(reply, allow_nan=False, separators=(",", ":")).encode() + b"\n"
    if len(frame) > _MAX_FRAME_BYTES:
        raise ValueError("Observation reply exceeds the protocol frame limit")
    try:
        stream.settimeout(_PEER_TIMEOUT_SECONDS)
        stream.sendall(frame)
    except OSError as error:
        raise _Disconnected from error


def _serve_controller(
    stream: socket.socket,
    description: _Description,
    read: Callable[[], Observation],
) -> None:
    greeting = _receive(stream, _Hello)
    if greeting.protocol_version != _PROTOCOL_VERSION:
        raise _Disconnected
    _send(
        stream,
        {
            **greeting.model_dump(mode="json"),
            **description.model_dump(),
            "angle_unit": "radians",
            "velocity_unit": "radians_per_second",
        },
    )
    for sequence in count(1):
        request = _receive(stream, _ReadRequest)
        if (
            request.connection_id != greeting.connection_id
            or request.request_id != sequence
        ):
            raise _Disconnected
        requested_at = capture_time_ns()
        sample = read()
        if not requested_at <= sample.captured_monotonic_ns <= capture_time_ns():
            raise ValueError("The driver must acquire a new observation on each read")
        description.validate_observation(sample)
        _send(
            stream,
            {
                **request.model_dump(mode="json"),
                **sample.model_dump(mode="json", exclude_none=True),
            },
        )


def serve_observations(
    socket_path: Path,
    *,
    control_group: str,
    joint_names: list[str],
    effort_unit: _EffortUnit,
    has_gripper: bool,
    read: Callable[[], Observation],
) -> Never:
    """Serve one local controller at a time, accepting new connections after loss.

    Use an absolute socket path in a private directory. Existing paths are
    never replaced. Provide the assigned control group, profile joint names
    without a group prefix, and the effort unit from the profile. Each call
    to read must acquire one new measurement within the controller's cycle.
    Sensor errors propagate to the driver process.
    """
    if not socket_path.is_absolute():
        raise ValueError("An observation socket needs an absolute path")
    description = _Description(
        control_group=control_group,
        joint_names=joint_names,
        effort_unit=effort_unit,
        has_gripper=has_gripper,
    )
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(socket_path))
        bound_socket = socket_path.lstat()
        try:
            socket_path.chmod(0o600)
            listener.listen(1)
            while True:
                stream, _ = listener.accept()
                with stream, suppress(_Disconnected):
                    _serve_controller(stream, description, read)
        finally:
            # WHY: A replacement driver may already own this path.
            with suppress(FileNotFoundError):
                if os.path.samestat(bound_socket, socket_path.lstat()):
                    socket_path.unlink()
