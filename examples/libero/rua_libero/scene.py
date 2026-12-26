import json
import os
import select
import sys
import time
from collections.abc import Iterator
from contextlib import redirect_stdout
from importlib import import_module
from importlib.util import find_spec
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import TextIO

from .protocol import (
    STEP_SECONDS,
    Command,
    JointSample,
    Mode,
    Reading,
    Ready,
    Sample,
    State,
    ToolSample,
)

TASK = "libero_spatial/pick_up_the_black_bowl_between_the_plate_and_the_ramekin_and_place_it_on_the_plate.bddl"
TOOL_ACTION = [0.01, -0.005, 0.002, 0.003, -0.001, 0.005, -1.0]


def configure(directory: Path) -> None:
    if checkout := os.environ.get("LIBERO_ROOT"):
        sys.path.insert(0, checkout)
    if "LIBERO_CONFIG_PATH" in os.environ:
        if not (Path(os.environ["LIBERO_CONFIG_PATH"]) / "config.yaml").is_file():
            raise ValueError("Use a configured LIBERO_CONFIG_PATH or unset it")
        return
    # WHY: A first-use prompt would consume bytes from the adapter's request pipe.
    package = find_spec("libero.libero") if find_spec("libero") else None
    if not package or not package.origin:
        raise ImportError("Install LIBERO or set LIBERO_ROOT to its checkout")
    root = Path(package.origin).parent
    locations = {
        "benchmark_root": root,
        "assets": root / "assets",
        "bddl_files": root / "bddl_files",
        "init_states": root / "init_files",
        "datasets": directory,
    }
    (directory / "config.yaml").write_text(json.dumps(locations, default=str))
    os.environ["LIBERO_CONFIG_PATH"] = str(directory)


class Panda:
    def __init__(self, mode: Mode) -> None:
        # CONSTRAINT: Import LIBERO only after installing the temporary config and checkout path.
        task_root = import_module("libero.libero").get_libero_path("bddl_files")
        environment = import_module("libero.libero.envs.env_wrapper").ControlEnv
        self.scene = environment(
            bddl_file_name=str(Path(task_root) / TASK),
            controller=mode.controller,
            control_freq=round(1 / STEP_SECONDS),
            has_renderer=False,
            has_offscreen_renderer=False,
            use_camera_obs=False,
            hard_reset=False,
        )
        scene = self.scene
        scene.seed(0)
        scene.reset()
        initial_path = (
            os.environ.get("LIBERO_INITIAL_STATE") if mode == Mode.OBSERVE else None
        )
        if initial_path:
            numpy = import_module("numpy")
            initial = numpy.load(initial_path, allow_pickle=False)
            if (
                initial.shape != scene.get_sim_state().shape
                or initial.dtype.kind != "f"
                or not numpy.isfinite(initial).all()
            ):
                raise ValueError("Expected a finite state vector for this exact task")
            scene.set_init_state(initial)
            if not numpy.array_equal(scene.get_sim_state(), initial):
                raise ValueError("The requested state was not restored exactly")
        self.restored_state = bool(initial_path)
        self.model, self.data = scene.sim.model, scene.sim.data
        robot = scene.robots[0]
        self.controller = robot.controller
        self.names = list(robot.robot_model.joints)
        indices = [self.model.joint_name2id(name) for name in self.names]
        self.positions = self.model.jnt_qposadr[indices]
        self.dofs = self.model.jnt_dofadr[indices]

    def state(self) -> State:
        return State(
            positions=self.data.qpos[self.positions].tolist(),
            velocities=self.data.qvel[self.dofs].tolist(),
            efforts=self.data.qfrc_actuator[self.dofs].tolist(),
        )

    def capture(self) -> Reading:
        # INVARIANT: Acquisition and the controller's request share CLOCK_MONOTONIC.
        return Reading(
            seconds=float(self.data.time),
            captured_monotonic_ns=time.clock_gettime_ns(time.CLOCK_MONOTONIC),
            state=self.state(),
        )

    def observe(self) -> Iterator[ToolSample]:
        action = import_module("numpy").asarray(TOOL_ACTION)
        step, reward = 0, 0.0
        # WHY: LIBERO advances independently of reads, with idle time for CPU sampling.
        next_step = time.monotonic() + 0.3
        while True:
            remaining = next_step - time.monotonic()
            if remaining <= 0:
                _, reward, done, _ = self.scene.step(action)
                if done:
                    return
                step += 1
                next_step = time.monotonic() + 0.3
            elif select.select([sys.stdin], [], [], remaining)[0]:
                if sys.stdin.readline() != "read\n":
                    return
                yield ToolSample(
                    step=step,
                    reading=self.capture(),
                    reward=float(reward),
                    success=bool(self.scene.check_success()),
                )

    def follow(self, command: Command) -> list[float]:
        numpy = import_module("numpy")
        controller = self.controller
        # CONSTRAINT: JOINT_POSITION accepts normalized deltas plus a neutral gripper input.
        error = numpy.asarray(command.positions) - self.data.qpos[self.positions]
        action = error * controller.input_max / controller.output_max
        if numpy.any(numpy.abs(action) > controller.input_max):
            raise ValueError("Target exceeds robosuite's action range")
        _, _, done, _ = self.scene.step(numpy.r_[action, 0.0])
        goal = controller.goal_qpos
        if done or not numpy.allclose(goal, command.positions, rtol=0.0, atol=1e-10):
            raise ValueError("The scene ended or rejected the joint targets")
        return goal.tolist()

    def simulate(self) -> Iterator[JointSample]:
        numpy = import_module("numpy")
        actuators_off = int(import_module("mujoco").mjtDisableBit.mjDSBL_ACTUATION)
        controller = self.controller
        if not (
            numpy.allclose(controller.output_max, -controller.output_min)
            and numpy.allclose(controller.input_max, -controller.input_min)
            and numpy.all(controller.output_max > 0)
            and numpy.all(controller.input_max > 0)
        ):
            raise ValueError("Expected symmetric joint action bounds")
        flags = self.model.opt.disableflags
        damping = self.model.dof_damping[self.dofs].copy()
        powered = False
        for index, line in enumerate(sys.stdin, 1):
            command = Command.model_validate_json(line)
            before = float(self.data.time)
            if command.powered:
                if not powered:
                    self.model.opt.disableflags = flags
                    self.model.dof_damping[self.dofs] = damping
                    self.scene.sim.forward()
                    controller.update(force=True)
                goal = self.follow(command)
            else:
                # WHY: A passive parking brake slows the unsupported arm under gravity.
                goal = None
                self.model.opt.disableflags = flags | actuators_off
                self.model.dof_damping[self.dofs] = 10_000.0
                for _ in range(round(command.seconds / self.model.opt.timestep)):
                    self.scene.sim.step()
            if abs(self.data.time - before - command.seconds) > 1e-10:
                raise ValueError("RUA and MuJoCo step durations disagree")
            powered = command.powered
            yield JointSample(
                step=index,
                reading=self.capture(),
                command=command,
                native_goal=goal,
            )


def main(mode: Mode, trace: TextIO, output: TextIO) -> None:
    panda = Panda(mode)
    try:
        ready = Ready(
            task=TASK,
            controller=panda.controller.name,
            joint_names=panda.names,
            state=panda.state(),
            restored_state=panda.restored_state,
        )
        print(ready.model_dump_json(), file=output, flush=True)
        samples: Iterator[Sample] = (
            panda.observe() if mode == Mode.OBSERVE else panda.simulate()
        )
        for sample in samples:
            message = sample.model_dump_json()
            print(message, file=trace, flush=True)
            print(message, file=output, flush=True)
    finally:
        panda.scene.close()


if __name__ == "__main__":
    for variable in ("MUJOCO_GL", "PYOPENGL_PLATFORM"):
        os.environ.setdefault(variable, "osmesa")
    for variable in ("NUMBA_DISABLE_JIT", "OPENBLAS_NUM_THREADS", "LP_NUM_THREADS"):
        os.environ.setdefault(variable, "1")
    protocol = sys.stdout
    with (
        TemporaryDirectory() as config,
        redirect_stdout(sys.stderr),
        Path(sys.argv[2]).open("x") as trace,
    ):
        configure(Path(config))
        main(Mode(sys.argv[1]), trace, protocol)
