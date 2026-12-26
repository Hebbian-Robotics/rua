import json
import socket
import tempfile
from pathlib import Path

import httpx2
import pytest

from examples.mujoco_sim.control_group_config import load_server_control_groups
from hebbian_rua.simulator import (
    PlantConnection,
    PlantDisconnected,
    SimState,
    SimStep,
)
from tests.fixture_server import (
    MUJOCO_PROFILE,
    REPOSITORY_ROOT,
    ServerProcess,
    resolve_simulator_control_group,
    robot_url,
    write_server_config,
)


def test_simulator_exchanges_plant_messages() -> None:
    with tempfile.TemporaryDirectory(prefix="rua-sim-", dir="/tmp") as directory:
        exchange_plant_messages(Path(directory))


def exchange_plant_messages(socket_directory: Path) -> None:
    socket_path = socket_directory / "arm.plant.sock"
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(socket_path))
        listener.listen()
        with PlantConnection.connect(socket_directory, "arm") as connection:
            server, _ = listener.accept()
            with server, server.makefile("rwb") as lines:
                state = SimState(positions=[0.1], velocities=[0.0], efforts=[0.0])
                connection.send_hello(["joint"], state)
                hello = json.loads(lines.readline())
                assert set(hello) == {"joint_names", "protocol_version", "state"}
                assert hello["protocol_version"] == 1
                assert hello["joint_names"] == ["joint"]
                hello_state = hello["state"]
                assert (
                    {"positions", "velocities", "efforts"}
                    <= set(hello_state)
                    <= {"positions", "velocities", "efforts", "gripper_angle"}
                )
                assert hello_state["positions"] == [0.1]
                assert hello_state["velocities"] == [0.0]
                assert hello_state["efforts"] == [0.0]
                lines.write(b'{"positions":[0.2],"seconds":0.01,"powered":true}\n')
                lines.flush()
                step = connection.read_step()
                assert step == SimStep(positions=[0.2], seconds=0.01, powered=True)
                connection.send_state(state)
                assert SimState.model_validate_json(lines.readline()) == state
                server.shutdown(socket.SHUT_RDWR)
                with pytest.raises(PlantDisconnected):
                    connection.read_step()


def test_simulator_rejects_invalid_arm_socket_name(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="socket name"):
        PlantConnection.connect(tmp_path, "../arm")


def test_simulator_receives_one_rotation_without_a_tool_or_jaw(
    server_binary: Path,
) -> None:
    profile = REPOSITORY_ROOT / "examples/rotary_joint/turntable.toml"
    config = resolve_simulator_control_group(
        server_binary, profile, control_group="turntable"
    )
    assert config.driven_joints == ["rotation"]
    assert config.lower_limits == [-1.57]
    assert config.upper_limits == [1.57]
    assert config.tool_link is None
    assert config.simulation_model.gripper_force_fraction is None


def test_the_fixture_rejects_a_mislabeled_legacy_controller_config(
    server_binary: Path, tmp_path: Path
) -> None:
    settings = resolve_simulator_control_group(server_binary).model_dump(mode="json")
    settings["simulation_model"]["effort_unit"] = "newton_metres"
    (tmp_path / ".simulator-control-groups.json").write_text('["arm"]')
    (tmp_path / "arm.json").write_text(json.dumps(settings))
    with pytest.raises(ValueError, match="requires percent_of_rated_load"):
        load_server_control_groups(tmp_path)


def test_simulator_and_server_state_use_the_selected_arm_in_a_reused_directory(
    server_binary: Path, tmp_path: Path
) -> None:
    profile = tmp_path / "workbench.toml"
    profile.write_text(
        f"extends = {json.dumps(str(MUJOCO_PROFILE))}\n"
        'control_groups = ["bench_a", "bench_b"]\n'
        "[base_poses.bench_b]\n"
        "position_meters = [0.025, 0.19, 0.04]\n"
        "yaw_radians = 0.4\n"
    )
    expected_base = {"position_meters": [0.025, 0.19, 0.04], "yaw_radians": 0.4}
    with tempfile.TemporaryDirectory(prefix="rua-sim-", dir="/tmp") as directory:
        work = Path(directory)
        (work / "bench_a.json").write_text("obsolete profile")
        (work / ".simulator-control-groups.json").write_text('["bench_a"]')
        server = ServerProcess(
            [
                "--local-only-no-remote-cameras",
                "--config",
                str(tmp_path / "server.json"),
                "--configuration-directory",
                str(
                    write_server_config(
                        tmp_path / "server.json", profile, "simulator", ("bench_b",)
                    )
                ),
                "--work-directory",
                directory,
                "--http-address",
                "127.0.0.1:0",
                "--media-address",
                "127.0.0.1:0",
                "--trace-directory",
                str(work / "traces"),
            ],
            executable=server_binary,
            workspace_database=tmp_path / "workspaces.sqlite3",
        )
        try:
            address = server.http_server()
            configs = load_server_control_groups(work)
            assert list(configs) == ["bench_b"]
            base_pose = configs["bench_b"].base_pose
            assert base_pose is not None
            assert base_pose.model_dump(mode="json") == expected_base
            response = httpx2.get(f"{robot_url(address)}/state", timeout=5)
            response.raise_for_status()
            (control_group,) = response.json()["control_groups"]
            assert control_group["control_group"] == "bench_b"
            assert control_group["base_pose"] == expected_base
        finally:
            server.stop()
        assert not (work / ".simulator-control-groups.json").exists()
