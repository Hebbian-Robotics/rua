import os
import subprocess
import sys
from collections.abc import Callable
from contextlib import suppress
from pathlib import Path

from hebbian_rua.observation import Observation, serve_observations
from hebbian_rua.simulator import PlantConnection, PlantDisconnected, SimState

from .protocol import JointSample, Mode, Ready, State, ToolSample

Exchange = Callable[[str], str]


def observe(run: Path, ready: Ready, exchange: Exchange) -> None:
    def read() -> Observation:
        sample = ToolSample.model_validate_json(exchange("read")).reading
        return Observation(
            captured_monotonic_ns=sample.captured_monotonic_ns,
            positions_radians=sample.state.positions,
            velocities_radians_per_second=sample.state.velocities,
            efforts=sample.state.efforts,
        )

    serve_observations(
        run / "panda.sock",
        control_group="panda",
        joint_names=ready.joint_names,
        effort_unit="newton_metres",
        has_gripper=False,
        read=read,
    )


def simulate(run: Path, ready: Ready, exchange: Exchange) -> None:
    def simulator_state(state: State) -> SimState:
        return SimState.model_validate(state.model_dump())

    with PlantConnection.connect(
        run / "work", "panda", step_timeout_seconds=20
    ) as plant:
        plant.send_hello(ready.joint_names, simulator_state(ready.state))
        while True:
            command = plant.read_step()
            reply = JointSample.model_validate_json(exchange(command.model_dump_json()))
            plant.send_state(simulator_state(reply.reading.state))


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
            match mode:
                case Mode.OBSERVE:
                    observe(run, ready, exchange)
                case Mode.JOINTS:
                    simulate(run, ready, exchange)
        finally:
            requests.close()


if __name__ == "__main__":
    with suppress(
        KeyboardInterrupt, PlantDisconnected, BrokenPipeError, ConnectionResetError
    ):
        main(Mode(sys.argv[1]), Path(sys.argv[2]).resolve())
