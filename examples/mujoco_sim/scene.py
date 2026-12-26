import copy
import math

import numpy as np
from control_group_config import ControlGroupConfig
from mujoco_runtime import mujoco
from settings import MujocoSettings
from so101_model import simulated_control_group_model

FRAME_WIDTH = 640
FRAME_HEIGHT = 480

# A wrist camera on each arm's camera board, the model's nominal mounting frame: +Z toward
# the scene, +Y toward the connector edge nearest the gripper. MuJoCo cameras look along
# local -Z, so the camera turns half a turn about X to look out of the board's front face.
WRIST_CAMERA_NAME = "wrist"
WRIST_CAMERA_POSITION = (0.0, 0.0, 0.016)
WRIST_CAMERA_QUATERNION = (0.0, 1.0, 0.0, 0.0)
WRIST_CAMERA_FIELD_OF_VIEW_DEGREES = 75.0


# Keep simulated saturation below the trip threshold, including float32 rounding.
SIMULATED_EFFORT_HEADROOM = 0.99


def scene_name(control_group: str, name: str) -> str:
    return f"{control_group}_{name}"


def command_delay_seconds(model: mujoco.MjModel, control_group: str) -> float:
    # WHY: The arm model carries the command delay fitted together with its servo response.
    numeric = model.numeric(scene_name(control_group, "command_delay_seconds"))
    return float(numeric.data[0])


def apply_profile_effort_limits(
    model: mujoco.MjModel,
    actuator_ids: list[int],
    config: ControlGroupConfig,
    settings: MujocoSettings,
) -> None:

    limits = np.asarray(config.joint_effort_limits, dtype=float)
    effort_scale = config.simulation_model.effort_per_newton_metre(
        settings.rated_actuator_force
    )
    limits *= SIMULATED_EFFORT_HEADROOM / effort_scale
    for actuator_id, limit in zip(actuator_ids, limits, strict=True):
        lower, upper = -float(limit), float(limit)
        if model.actuator_forcelimited[actuator_id]:
            lower = max(lower, float(model.actuator_forcerange[actuator_id, 0]))
            upper = min(upper, float(model.actuator_forcerange[actuator_id, 1]))
        if lower >= upper:
            raise ValueError(
                "Effort budget conflicts with the actuator's existing force range"
            )
        model.actuator_forcelimited[actuator_id] = True
        model.actuator_forcerange[actuator_id] = [lower, upper]


def compile_scene(
    configs: dict[str, ControlGroupConfig],
    settings: MujocoSettings,
) -> mujoco.MjModel:
    spec = mujoco.MjSpec.from_file(str(settings.environment))
    for control_group, config in configs.items():
        control_group_model, camera_board_frame = simulated_control_group_model(
            config.urdf
        )
        base = config.base_pose
        position = [0.0, 0.0, 0.0] if base is None else base.position_meters
        yaw = 0.0 if base is None else base.yaw_radians
        frame = spec.worldbody.add_frame(
            pos=position, quat=[math.cos(yaw / 2), 0.0, 0.0, math.sin(yaw / 2)]
        )
        control_group_spec = mujoco.MjSpec.from_file(str(control_group_model))
        control_group_spec.body(camera_board_frame).add_camera(
            name=WRIST_CAMERA_NAME,
            pos=WRIST_CAMERA_POSITION,
            quat=WRIST_CAMERA_QUATERNION,
            fovy=WRIST_CAMERA_FIELD_OF_VIEW_DEGREES,
        )
        # WHY: Attaching keeps the scene's solver options; the arm model's own (elliptic cones
        # and impedance ratio) come from the fitted model. The settings then set
        # the timestep and integrator.
        scene_options = spec.option
        control_group_options = control_group_spec.option
        scene_options.cone = control_group_options.cone
        scene_options.impratio = control_group_options.impratio
        scene_options.iterations = control_group_options.iterations
        scene_options.ls_iterations = control_group_options.ls_iterations
        scene_options.timestep = control_group_options.timestep
        scene_options.integrator = control_group_options.integrator
        apply_joint_stops(
            control_group_spec,
            config.server.joint_names,
            config.lower_limits,
            config.upper_limits,
        )
        frame.attach_body(
            control_group_spec.worldbody.first_body(), scene_name(control_group, ""), ""
        )
    model = spec.compile()
    model.opt.timestep = settings.timestep_seconds
    model.opt.integrator = {
        "euler": mujoco.mjtIntegrator.mjINT_EULER,
        "implicitfast": mujoco.mjtIntegrator.mjINT_IMPLICITFAST,
    }[settings.integrator]
    return model


def camera_snapshot(model: mujoco.MjModel, data: mujoco.MjData) -> mujoco.MjData:
    # WHY: mj_step integrates joints after computing camera and geometry poses.
    # Refresh those poses on demand without changing the plant's feedback.
    snapshot = copy.copy(data)
    mujoco.mj_fwdPosition(model, snapshot)
    return snapshot


def overview_camera(configs: dict[str, ControlGroupConfig]) -> mujoco.MjvCamera:

    base_positions = [
        config.base_pose.position_meters if config.base_pose else (0.0, 0.0, 0.0)
        for config in configs.values()
    ]
    centre = [
        sum(axis) / len(base_positions) for axis in zip(*base_positions, strict=True)
    ]
    spread = max(math.dist(position, centre) for position in base_positions)
    camera = mujoco.MjvCamera()
    camera.lookat[:] = np.add((0.15, 0.0, 0.1), centre)
    camera.distance = 0.75 + 2 * spread
    camera.azimuth = 135
    camera.elevation = -25
    return camera


def apply_joint_stops(
    control_group_spec: mujoco.MjSpec,
    joint_names: list[str],
    lower: list[float],
    upper: list[float],
) -> None:
    for name, low, high in zip(joint_names, lower, upper, strict=True):
        joint = control_group_spec.joint(name)
        if joint is None:
            raise ValueError(f"MuJoCo arm model has no joint named {name!r}")
        actuator = control_group_spec.actuator(name)
        if actuator is None:
            raise ValueError(f"MuJoCo arm model has no actuator named {name!r}")
        joint.limited = mujoco.mjtLimited.mjLIMITED_TRUE
        joint.range = [low, high]
        actuator.ctrllimited = mujoco.mjtLimited.mjLIMITED_TRUE
        actuator.ctrlrange = [low, high]


def build_scene(
    configs: dict[str, ControlGroupConfig],
    settings: MujocoSettings,
) -> tuple[mujoco.MjModel, mujoco.MjData]:
    model = compile_scene(configs, settings)
    data = mujoco.MjData(model)
    for control_group, config in configs.items():
        joint_names = config.server.joint_names
        start_pose = config.simulation_model.initial_joint_positions_radians
        actuator_ids = [
            int(model.actuator(scene_name(control_group, name)).id)
            for name in joint_names
        ]
        # WHY: An arm whose load is reported by its target lead keeps its servos' full stall
        # torque, as on hardware: the server's effort guard trips on that reported load.
        if config.reported_load_percent_per_radian_of_lead is None:
            apply_profile_effort_limits(model, actuator_ids, config, settings)
        for name, angle in zip(
            joint_names,
            settings.start_pose_radians if start_pose is None else start_pose,
            strict=True,
        ):
            joint = model.joint(scene_name(control_group, name))
            # WHY: The physical rest reference can extend beyond this arm's simulated stops.
            if model.jnt_limited[joint.id]:
                lower, upper = model.jnt_range[joint.id]
                angle = float(np.clip(angle, lower, upper))
            data.qpos[int(joint.qposadr[0])] = angle
            data.ctrl[int(model.actuator(scene_name(control_group, name)).id)] = angle
        gripper_force_fraction = config.simulation_model.gripper_force_fraction
        if gripper_force_fraction is not None:
            # The servo's torque limit caps the grip, as on the hardware.
            gripper = int(
                model.actuator(scene_name(control_group, settings.gripper_joint)).id
            )
            model.actuator_forcerange[gripper] *= gripper_force_fraction
            address = int(
                model.joint(scene_name(control_group, settings.gripper_joint)).qposadr[
                    0
                ]
            )
            data.ctrl[gripper] = data.qpos[address]
    mujoco.mj_forward(model, data)
    return model, data
