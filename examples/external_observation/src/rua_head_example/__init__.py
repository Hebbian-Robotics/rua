import argparse
import json
import shutil
import signal
from pathlib import Path

from hebbian_rua.observation import Observation, capture_time_ns, serve_observations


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
            positions_radians=positions,
            velocities_radians_per_second=[0.0, 0.0],
            efforts=[0.0, 0.0],
        )

    try:
        # WHY: Let the helper clean up its socket on a service manager's normal stop.
        signal.signal(signal.SIGTERM, signal.default_int_handler)
        serve_observations(
            directory / "head.sock",
            control_group="bench",
            joint_names=["pan", "tilt"],
            effort_unit="newton_metres",
            has_gripper=False,
            read=read,
        )
    except KeyboardInterrupt:
        return
