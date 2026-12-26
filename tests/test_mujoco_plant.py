import importlib
import socket
from pathlib import Path

import pytest

from examples.mujoco_sim.settings import MujocoSettings
from hebbian_rua.simulator import PlantConnection, SimStep
from tests.fixture_server import resolve_simulator_control_group


def test_newton_metre_and_load_profiles_report_different_joint_efforts(
    server_binary: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    mujoco = pytest.importorskip("mujoco")
    monkeypatch.syspath_prepend(
        str(Path(__file__).resolve().parents[1] / "examples/mujoco_sim")
    )
    plant = importlib.import_module("sim_plant")
    profile = tmp_path / "torque.toml"
    profile.write_text(
        'extends = "so101-sim-only-no-real-arm"\n'
        '[effort]\nunit = "newton_metres"\n'
        "joint_effort_limits = [1, 1, 1, 1, 1]\n"
    )
    torque = resolve_simulator_control_group(server_binary, profile)
    load = resolve_simulator_control_group(server_binary)
    joint_names = torque.server.joint_names
    bodies = "".join(
        f'<body pos="{index} 0 0"><joint name="{name}" type="hinge"/>'
        '<geom type="sphere" size="0.1" mass="1"/></body>'
        for index, name in enumerate(joint_names)
    )
    actuators = "".join(
        f'<position joint="{name}" name="{name}" kp="5"/>' for name in joint_names
    )
    model = mujoco.MjModel.from_xml_string(
        f"<mujoco><worldbody>{bodies}</worldbody><actuator>{actuators}</actuator></mujoco>"
    )
    for config, expected in [
        (torque, [0.5] * 5),
        (load, [24.5, 29.8, 32.8, 27.4, 26.5]),
    ]:
        effort_scale = config.simulation_model.effort_per_newton_metre(
            MujocoSettings().rated_actuator_force
        )
        load_slopes = config.reported_load_percent_per_radian_of_lead
        data = mujoco.MjData(model)
        simulator_socket, server_socket = socket.socketpair()
        with server_socket, PlantConnection(simulator_socket) as transport:
            connection = plant._open(
                model,
                data,
                "arm",
                plant.PlantControlGroup(
                    config.server.joint_names,
                    config.server.joint_names,
                    effort_per_newton_metre=effort_scale,
                    reported_load_percent_per_radian_of_lead=load_slopes,
                ),
                transport,
            )
            step = SimStep(positions=[0.1] * 5, powered=True, seconds=0.01)
            plant._apply(data, connection, step, 0.0)
            plant._deliver(data, connection, 0.0)
            mujoco.mj_forward(model, data)
            assert data.actuator_force == pytest.approx([0.5] * 5)
            assert plant._state(data, connection).efforts == pytest.approx(expected)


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
