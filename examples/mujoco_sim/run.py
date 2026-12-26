import io
from pathlib import Path

import cyclopts
from camera_server import CAMERA_SOCKET_NAME, CameraServer
from control_group_config import load_server_control_groups
from mujoco_runtime import mujoco
from PIL import Image
from scene import (
    FRAME_HEIGHT,
    FRAME_WIDTH,
    WRIST_CAMERA_NAME,
    build_scene,
    camera_snapshot,
    command_delay_seconds,
    overview_camera,
    scene_name,
)
from settings import MujocoSettings
from sim_plant import PlantControlGroup, serve_plants

CLI_HELP = """Development fixture for plant transport, control and camera validation.

Start the server with a simulation profile, then run this fixture with the
same socket directory. It supplies one overview and each control_group's
wrist camera. Users own their simulator; see docs/simulators.md for the public
adapter contract.
"""

command_line = cyclopts.App(help=CLI_HELP)


@command_line.default
def main(socket_directory: Path, *, timestep_seconds: float | None = None) -> None:
    configs = load_server_control_groups(socket_directory)
    settings = (
        MujocoSettings()
        if timestep_seconds is None
        else MujocoSettings(timestep_seconds=timestep_seconds)
    )
    model, data = build_scene(configs, settings)
    renderer: mujoco.Renderer | None = None

    # Each arm's wrist camera rides on its gripper: "wrist" for one arm,
    # "<arm>_wrist" for several. The scene names it "<arm>_wrist".
    wrist_cameras = {
        WRIST_CAMERA_NAME
        if len(configs) == 1
        else scene_name(control_group, WRIST_CAMERA_NAME): scene_name(
            control_group, WRIST_CAMERA_NAME
        )
        for control_group in configs
    }

    camera_views: dict[str, mujoco.MjvCamera | str] = {
        "overview": overview_camera(configs),
        **wrist_cameras,
    }

    def render(camera: str) -> bytes:
        nonlocal renderer
        # Created on first use, on this thread, which owns the GL context.
        if renderer is None:
            renderer = mujoco.Renderer(model, FRAME_HEIGHT, FRAME_WIDTH)
        snapshot = camera_snapshot(model, data)
        renderer.update_scene(snapshot, camera=camera_views[camera])
        encoded = io.BytesIO()
        Image.fromarray(renderer.render()).save(encoded, format="JPEG", quality=85)
        return encoded.getvalue()

    cameras = CameraServer(
        socket_directory / CAMERA_SOCKET_NAME,
        sorted(camera_views),
        render,
    )
    control_groups = {}
    for control_group, config in configs.items():
        if config.sim_plant is None:
            raise ValueError(
                f"{control_group}: server did not configure a simulator plant"
            )
        scene_joints = [
            scene_name(control_group, name) for name in config.server.joint_names
        ]
        gripper = (
            scene_name(control_group, settings.gripper_joint)
            if config.simulation_model.gripper_force_fraction is not None
            else None
        )
        control_groups[control_group] = PlantControlGroup(
            joint_names=scene_joints,
            controller_joint_names=config.driven_joints,
            actuator_names=scene_joints,
            gripper_joint=gripper,
            gripper_actuator=gripper,
            effort_per_newton_metre=config.simulation_model.effort_per_newton_metre(
                settings.rated_actuator_force
            ),
            reported_load_percent_per_radian_of_lead=config.reported_load_percent_per_radian_of_lead,
            command_delay_seconds=command_delay_seconds(model, control_group),
            step_timeout_seconds=config.sim_plant.reply_timeout_seconds,
        )
    try:
        serve_plants(
            model,
            data,
            control_groups,
            socket_directory,
            after_step=cameras.serve_pending,
        )
    finally:
        cameras.close()
        if renderer is not None:
            renderer.close()


if __name__ == "__main__":
    command_line()
