"""Socket transport for a simulator implementing one server control group."""

import socket
import time
from pathlib import Path
from types import TracebackType

from hebbian_rua.simulator.contract import SimHello, SimState, SimStep

PROTOCOL_VERSION = 1
SOCKET_POLL_SECONDS = 0.05
DEFAULT_STEP_TIMEOUT_SECONDS = 5.0


class PlantDisconnected(ConnectionError):
    """The server closed its plant connection."""


class PlantConnection:
    """Exchange plant messages with one server control group over a Unix socket."""

    def __init__(
        self,
        stream: socket.socket,
        *,
        step_timeout_seconds: float = DEFAULT_STEP_TIMEOUT_SECONDS,
    ) -> None:
        stream.settimeout(step_timeout_seconds)
        self._stream = stream
        self._lines = stream.makefile("rwb")

    @classmethod
    def connect(
        cls,
        socket_directory: Path,
        control_group: str,
        *,
        timeout_seconds: float = 60.0,
        step_timeout_seconds: float = DEFAULT_STEP_TIMEOUT_SECONDS,
    ) -> "PlantConnection":
        """Connect to a control group's plant socket, waiting for the server to listen."""
        if (
            not control_group
            or Path(control_group).name != control_group
            or control_group in {".", ".."}
        ):
            raise ValueError("Control group must be a single nonempty socket name")
        path = socket_directory / f"{control_group}.plant.sock"
        deadline = time.monotonic() + timeout_seconds
        while True:
            stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                stream.connect(str(path))
                return cls(stream, step_timeout_seconds=step_timeout_seconds)
            except OSError as error:
                stream.close()
                if time.monotonic() >= deadline:
                    raise TimeoutError(f"No server is listening at {path}") from error
                time.sleep(
                    min(SOCKET_POLL_SECONDS, max(0, deadline - time.monotonic()))
                )

    def send_hello(self, joint_names: list[str], state: SimState) -> None:
        """Send the initial joint order and measured state."""
        self._write(
            SimHello(
                protocol_version=PROTOCOL_VERSION, joint_names=joint_names, state=state
            )
        )

    def read_step(self) -> SimStep:
        """Read the next target and simulation duration from the server."""
        try:
            line = self._lines.readline()
        except TimeoutError as error:
            raise PlantDisconnected(
                "Timed out waiting for the server's next plant step"
            ) from error
        if not line:
            raise PlantDisconnected("The server closed the plant connection")
        return SimStep.model_validate_json(line)

    def send_state(self, state: SimState) -> None:
        """Send measured state after advancing the simulator."""
        self._write(state)

    def _write(self, message: SimHello | SimState) -> None:
        self._lines.write(message.model_dump_json(exclude_none=True).encode() + b"\n")
        self._lines.flush()

    def close(self) -> None:
        """Close the connection and its socket."""
        try:
            self._lines.close()
        finally:
            self._stream.close()

    def __enter__(self) -> "PlantConnection":
        return self

    def __exit__(
        self,
        exception_type: type[BaseException] | None,
        exception: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        self.close()
