import importlib
import socket
from pathlib import Path

import pytest

from hebbian_rua.simulator import PlantConnection, SimStep


def test_camera_poses_match_the_integrated_joint_position(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mujoco = pytest.importorskip("mujoco")
    monkeypatch.syspath_prepend(
        str(Path(__file__).resolve().parents[1] / "examples/mujoco_sim")
    )
    scene = importlib.import_module("scene")
    model = mujoco.MjModel.from_xml_string("""
        <mujoco>
          <option timestep="0.005" gravity="0 0 0"/>
          <worldbody>
            <body>
              <joint type="slide" axis="1 0 0"/>
              <geom type="sphere" size="0.01" mass="1"/>
              <camera name="wrist" pos="0 0 0.1"/>
            </body>
          </worldbody>
        </mujoco>
    """)
    data = mujoco.MjData(model)
    data.qvel[0] = 0.4
    mujoco.mj_step(model, data)
    position = float(data.qpos[0])
    camera_before = data.cam_xpos.copy()
    geometry_before = data.geom_xpos.copy()
    assert position == pytest.approx(0.002)

    frame = scene.camera_snapshot(model, data)
    assert frame.cam_xpos[0, 0] == pytest.approx(position)
    assert frame.geom_xpos[0, 0] == pytest.approx(position)
    assert data.time == pytest.approx(model.opt.timestep)
    assert data.qpos[0] == position
    assert (data.cam_xpos == camera_before).all()
    assert (data.geom_xpos == geometry_before).all()


def test_unpowered_actuators_release_and_powered_commands_restore_torque(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mujoco = pytest.importorskip("mujoco")
    monkeypatch.syspath_prepend(
        str(Path(__file__).resolve().parents[1] / "examples/mujoco_sim")
    )
    plant = importlib.import_module("sim_plant")
    model = mujoco.MjModel.from_xml_string("""
        <mujoco>
          <worldbody>
            <body pos="0 0 1">
              <joint name="arm" type="slide" axis="0 0 1"/>
              <geom type="sphere" size="0.1" mass="1"/>
            </body>
            <body pos="1 0 1">
              <joint name="gripper" type="slide" axis="0 0 1"/>
              <geom type="sphere" size="0.1" mass="1"/>
            </body>
          </worldbody>
          <actuator>
            <position name="control_group_servo" joint="arm" kp="100" kv="5"/>
            <position name="gripper_servo" joint="gripper" kp="100" kv="5"/>
          </actuator>
        </mujoco>
    """)
    data = mujoco.MjData(model)
    simulator_socket, server_socket = socket.socketpair()
    with server_socket, PlantConnection(simulator_socket) as transport:
        connection = plant._open(
            model,
            data,
            "arm",
            plant.PlantControlGroup(
                ["arm"],
                ["control_group_servo"],
                gripper_joint="gripper",
                gripper_actuator="gripper_servo",
                command_delay_seconds=0.01,
            ),
            transport,
        )
        plant._apply(
            data, connection, SimStep(positions=[0.0], powered=False, seconds=0.1), 0.0
        )
        for _ in range(50):
            mujoco.mj_step(model, data)
        assert all(position < -0.01 for position in data.qpos)
        assert all(force == 0 for force in data.actuator_force)

        plant._apply(
            data,
            connection,
            SimStep(positions=[0.0], gripper_angle=0.0, powered=True, seconds=0.1),
            0.1,
        )
        plant._deliver(data, connection, 0.1)
        mujoco.mj_forward(model, data)
        assert all(force == 0 for force in data.actuator_force)
        plant._deliver(data, connection, 0.11)
        mujoco.mj_forward(model, data)
        assert all(force > 0 for force in data.actuator_force)

        plant._apply(
            data,
            connection,
            SimStep(positions=[0.0], gripper_angle=0.0, powered=True, seconds=0.1),
            0.12,
        )
        plant._apply(
            data,
            connection,
            SimStep(positions=[0.0], powered=False, seconds=0.1),
            0.125,
        )
        plant._deliver(data, connection, 0.14)
        mujoco.mj_forward(model, data)
        assert all(force == 0 for force in data.actuator_force)
