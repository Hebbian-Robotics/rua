from collections import deque
from collections.abc import Callable, Mapping
from contextlib import ExitStack
from dataclasses import dataclass
from pathlib import Path

from mujoco_runtime import mujoco

from hebbian_rua.simulator import PlantConnection, PlantDisconnected, SimState, SimStep
from hebbian_rua.simulator.connection import DEFAULT_STEP_TIMEOUT_SECONDS


@dataclass(frozen=True)
class PlantControlGroup:
    joint_names: list[str]
    actuator_names: list[str]
    gripper_joint: str | None = None
    # The bus round trip: each commanded target reaches the actuators this long after
    # its step arrives. The actuators' own gains carry the servos' following lag.
    # Zero applies the command at once.
    command_delay_seconds: float = 0.0
    step_timeout_seconds: float = DEFAULT_STEP_TIMEOUT_SECONDS
    gripper_actuator: str | None = None
    # Scale MuJoCo's actuator effort to the units expected by the server.
    effort_per_newton_metre: float = 1.0
    # Report each joint's load as this many percent per radian its latest commanded target
    # leads the joint, capped at 100, as the SO-101's servos do; None reports actuator force.
    reported_load_percent_per_radian_of_lead: list[float] | None = None
    # The robot description's names for the same joints (the arm's, then the
    # gripper's), which the controller drives by. Give them when your scene names
    # differ from the URDF's, as with a prefix per arm; defaults to the scene names.
    controller_joint_names: list[str] | None = None


@dataclass
class _Connection:
    transport: PlantConnection
    model: mujoco.MjModel
    joint_addresses: list[int]
    velocity_addresses: list[int]
    actuator_ids: list[int]
    actuator_parameters: list[tuple[int, list[float], list[float]]]
    gripper_address: int | None
    gripper_actuator_id: int | None
    effort_per_newton_metre: float
    reported_load_percent_per_radian_of_lead: list[float] | None
    # The latest commanded arm targets, before the bus delay; None while unpowered.
    latest_targets: list[float] | None
    joint_names: list[str]
    command_delay_seconds: float
    # Commanded targets not yet delivered, with the simulated time each is due.
    pending: deque[tuple[float, SimStep]]


def _state(mujoco_data: mujoco.MjData, connection: _Connection) -> SimState:
    gripper_angle = (
        None
        if connection.gripper_address is None
        else float(mujoco_data.qpos[connection.gripper_address])
    )
    positions = [float(mujoco_data.qpos[a]) for a in connection.joint_addresses]
    return SimState(
        positions=positions,
        velocities=[float(mujoco_data.qvel[a]) for a in connection.velocity_addresses],
        efforts=_efforts(mujoco_data, connection, positions),
        gripper_angle=gripper_angle,
    )


def _efforts(
    mujoco_data: mujoco.MjData, connection: _Connection, positions: list[float]
) -> list[float]:
    slopes = connection.reported_load_percent_per_radian_of_lead
    if slopes is None:
        return [
            abs(float(mujoco_data.actuator_force[a]))
            * connection.effort_per_newton_metre
            for a in connection.actuator_ids
        ]
    if connection.latest_targets is None:
        return [0.0] * len(positions)
    return [
        min(100.0, slope * abs(target - position))
        for slope, target, position in zip(
            slopes, connection.latest_targets, positions, strict=True
        )
    ]


def _open(
    model: mujoco.MjModel,
    data: mujoco.MjData,
    name: str,
    control_group: PlantControlGroup,
    transport: PlantConnection,
) -> _Connection:
    if (control_group.gripper_joint is None) != (
        control_group.gripper_actuator is None
    ):
        raise ValueError(f"{name}: a gripper needs both its joint and its actuator")
    gripper_address = (
        None
        if control_group.gripper_joint is None
        else int(model.joint(control_group.gripper_joint).qposadr[0])
    )
    gripper_actuator_id = (
        None
        if control_group.gripper_actuator is None
        else int(model.actuator(control_group.gripper_actuator).id)
    )
    actuator_ids = [
        int(model.actuator(actuator).id) for actuator in control_group.actuator_names
    ]
    all_actuator_ids = [
        *actuator_ids,
        *([] if gripper_actuator_id is None else [gripper_actuator_id]),
    ]
    connection = _Connection(
        transport=transport,
        model=model,
        joint_addresses=[
            int(model.joint(joint).qposadr[0]) for joint in control_group.joint_names
        ],
        velocity_addresses=[
            int(model.joint(joint).dofadr[0]) for joint in control_group.joint_names
        ],
        actuator_ids=actuator_ids,
        actuator_parameters=[
            (
                actuator,
                model.actuator_gainprm[actuator].tolist(),
                model.actuator_biasprm[actuator].tolist(),
            )
            for actuator in all_actuator_ids
        ],
        gripper_address=gripper_address,
        gripper_actuator_id=gripper_actuator_id,
        effort_per_newton_metre=control_group.effort_per_newton_metre,
        reported_load_percent_per_radian_of_lead=control_group.reported_load_percent_per_radian_of_lead,
        latest_targets=None,
        command_delay_seconds=control_group.command_delay_seconds,
        pending=deque(),
        joint_names=control_group.controller_joint_names
        or [
            *control_group.joint_names,
            *(
                []
                if control_group.gripper_joint is None
                else [control_group.gripper_joint]
            ),
        ],
    )
    transport.send_hello(connection.joint_names, _state(data, connection))
    return connection


def serve_plants(
    model: mujoco.MjModel,
    data: mujoco.MjData,
    control_groups: Mapping[str, PlantControlGroup],
    socket_directory: Path,
    *,
    after_step: Callable[[], None] | None = None,
    connect_timeout_seconds: float = 60.0,
) -> None:

    with ExitStack() as stack:
        connections = [
            _open(
                model,
                data,
                name,
                control_group,
                stack.enter_context(
                    PlantConnection.connect(
                        socket_directory,
                        name,
                        timeout_seconds=connect_timeout_seconds,
                        step_timeout_seconds=control_group.step_timeout_seconds,
                    )
                ),
            )
            for name, control_group in control_groups.items()
        ]
        simulated_seconds = 0.0
        try:
            while True:
                steps = [connection.transport.read_step() for connection in connections]
                for connection, step in zip(connections, steps, strict=True):
                    _apply(data, connection, step, simulated_seconds)
                substeps = max(1, round(steps[0].seconds / model.opt.timestep))
                for _ in range(substeps):
                    for connection in connections:
                        _deliver(data, connection, simulated_seconds)
                    mujoco.mj_step(model, data)
                    simulated_seconds += model.opt.timestep
                if after_step is not None:
                    after_step()
                for connection in connections:
                    connection.transport.send_state(_state(data, connection))
        except (PlantDisconnected, BrokenPipeError, ConnectionResetError):
            return


def _apply(
    data: mujoco.MjData, connection: _Connection, step: SimStep, now: float
) -> None:

    if len(step.positions) != len(connection.actuator_ids):
        raise ValueError(
            f"Step has {len(step.positions)} targets for {len(connection.actuator_ids)} actuators"
        )
    if step.powered:
        connection.pending.append((now + connection.command_delay_seconds, step))
        connection.latest_targets = list(step.positions)
    else:
        connection.pending.clear()
        connection.latest_targets = None
        for actuator, _, _ in connection.actuator_parameters:
            connection.model.actuator_gainprm[actuator] = 0
            connection.model.actuator_biasprm[actuator] = 0


def _set_gripper(
    data: mujoco.MjData, connection: _Connection, target: float | None
) -> None:
    if connection.gripper_actuator_id is not None:
        assert connection.gripper_address is not None
        data.ctrl[connection.gripper_actuator_id] = (
            data.qpos[connection.gripper_address] if target is None else target
        )


def _deliver(data: mujoco.MjData, connection: _Connection, now: float) -> None:
    # WHY: A nanosecond of slack keeps float rounding in the clock from holding a due target back.
    while connection.pending and connection.pending[0][0] <= now + 1e-9:
        _, step = connection.pending.popleft()
        for actuator, gain, bias in connection.actuator_parameters:
            connection.model.actuator_gainprm[actuator] = gain
            connection.model.actuator_biasprm[actuator] = bias
        for actuator, target in zip(
            connection.actuator_ids, step.positions, strict=True
        ):
            data.ctrl[actuator] = target
        _set_gripper(data, connection, step.gripper_angle)
