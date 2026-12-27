import argparse
import json
import shutil
import signal
from pathlib import Path

from hebbian_rua.adapters import (
    EffortUnit,
    JointAdapter,
    JointState,
    Observation,
    capture_time_ns,
)


def main() -> None:
    parser = argparse.ArgumentParser(description="Read a virtual pan and tilt sensor")
    parser.add_argument("operation", choices=("init", "serve"))
    parser.add_argument("directory", type=Path)
    arguments = parser.parse_args()
    directory = arguments.directory.resolve()
    if arguments.operation == "init":
        shutil.copytree(Path(__file__).with_name("files"), directory)
        return

    def read() -> Observation:
        # WHY: The two virtual dials are stationary and unloaded at each read.
        positions = json.loads((directory / "angles.json").read_text())
        return Observation(
            captured_monotonic_ns=capture_time_ns(),
            state=JointState(
                positions=positions, velocities=[0.0, 0.0], efforts=[0.0, 0.0]
            ),
        )

    try:
        # WHY: Let the helper clean up its socket on a service manager's normal stop.
        signal.signal(signal.SIGTERM, signal.default_int_handler)
        JointAdapter(
            control_group="bench",
            joint_names=("pan", "tilt"),
            effort_unit=EffortUnit.newton_metres,
        ).serve_observations(
            directory / "head.sock",
            read=read,
        )
    except KeyboardInterrupt:
        return
