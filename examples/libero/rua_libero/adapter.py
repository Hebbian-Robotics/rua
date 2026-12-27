import os
import subprocess
import sys
from collections.abc import Callable
from contextlib import suppress
from pathlib import Path

from hebbian_rua.adapters import (
    EffortUnit,
    JointAdapter,
    JointState,
    Observation,
    SimStep,
)
from hebbian_rua.simulator import PlantDisconnected

from .protocol import JointSample, Mode, Ready, State, ToolSample

Exchange = Callable[[str], str]


def joint_state(state: State) -> JointState:
    return JointState.model_validate(state.model_dump())


def serve(mode: Mode, run: Path, ready: Ready, exchange: Exchange) -> None:
    adapter = JointAdapter(
        control_group="panda",
        joint_names=tuple(ready.joint_names),
        effort_unit=EffortUnit.newton_metres,
    )

    def read() -> Observation:
        sample = ToolSample.model_validate_json(exchange("read")).reading
        return Observation(
            captured_monotonic_ns=sample.captured_monotonic_ns,
            state=joint_state(sample.state),
        )

    def step(command: SimStep) -> JointState:
        reply = JointSample.model_validate_json(exchange(command.model_dump_json()))
        return joint_state(reply.reading.state)

    match mode:
        case Mode.OBSERVE:
            adapter.serve_observations(run / "panda.sock", read=read)
        case Mode.JOINTS:
            adapter.serve_simulation(
                run / "work",
                initial=joint_state(ready.state),
                step=step,
                step_timeout_seconds=20,
            )


def main(mode: Mode, run: Path) -> None:
    command = [
        os.environ.get("LIBERO_PYTHON", sys.executable),
        "-Bu",
        "-m",
        "rua_libero.scene",
        mode,
        str(run / "physics.jsonl"),
    ]
    with subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
    ) as scene:
        assert scene.stdin is not None
        assert scene.stdout is not None
        requests, replies = scene.stdin, scene.stdout

        def exchange(message: str) -> str:
            print(message, file=requests, flush=True)
            return replies.readline()

        try:
            ready = Ready.model_validate_json(replies.readline())
            if ready.controller != mode.controller:
                raise ValueError("Unexpected LIBERO controller")
            (run / "initial.json").write_text(ready.model_dump_json(indent=2) + "\n")
            serve(mode, run, ready, exchange)
        finally:
            requests.close()


if __name__ == "__main__":
    with suppress(
        KeyboardInterrupt, PlantDisconnected, BrokenPipeError, ConnectionResetError
    ):
        main(Mode(sys.argv[1]), Path(sys.argv[2]).resolve())
