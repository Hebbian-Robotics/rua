import json
import os
import subprocess
from pathlib import Path

import mujoco
import numpy as np
import pytest

from examples.mujoco_sim.so101_model import So101MujocoModelPin
from tests.fixture_station import resolve_simulator_arm

REPOSITORY = Path(__file__).resolve().parent.parent
ACTION_TOLERANCE = 2e-4
JOINT_TARGET_TOLERANCE = 1e-5


def test_replay_matches_the_reference_controller(
    server_binary: Path, tmp_path: Path
) -> None:
    golden_directory_setting = os.environ.get("SO101_POLICY_GOLDEN_DIR")
    if not golden_directory_setting:
        pytest.skip(
            "Set SO101_POLICY_GOLDEN_DIR to the reference replay data directory"
        )
    golden_directory = Path(golden_directory_setting).expanduser()
    golden_path = golden_directory / "golden.npz"
    # CONSTRAINT: Replay needs the ONNX model that produced the reference trace.
    onnx_path = golden_directory / "policy.onnx"
    training_model = So101MujocoModelPin.load().model_path
    if (
        not golden_path.is_file()
        or not onnx_path.is_file()
        or not training_model.is_file()
    ):
        pytest.skip("Golden data or its policy model are unavailable")
    if not os.environ.get("ORT_DYLIB_PATH"):
        pytest.skip("Set ORT_DYLIB_PATH to run the optional policy replay")
    golden = np.load(golden_path)
    recorded = json.loads((golden_directory / "golden.json").read_text())

    policy_profile = REPOSITORY / "examples/mujoco_sim/profiles/policy.toml"
    replay_profile = tmp_path / "policy.toml"
    replay_profile.write_text(
        f"extends = {json.dumps(str(policy_profile))}\n"
        f"[policy]\nonnx = {json.dumps(str(onnx_path))}\n"
    )
    config = resolve_simulator_arm(server_binary, replay_profile)
    trace_path = tmp_path / "replay.json"
    trace_path.write_text(
        json.dumps(
            {
                "urdf": str(config.urdf),
                "arm_joints": config.driven_joints[: len(config.station.joint_names)],
                "tool_link": config.tool_link,
                "onnx": str(onnx_path),
                "steps": [
                    {
                        "reset": bool(golden["reset"][index]),
                        "positions": golden["measured_joints"][index].tolist(),
                        "velocities": golden["measured_velocities"][index].tolist(),
                        "target_position": golden["target_position"][index].tolist(),
                        "target_quaternion": golden["target_quaternion"][
                            index
                        ].tolist(),
                    }
                    for index in range(len(golden["step"]))
                ],
            }
        )
    )
    result = subprocess.run(
        [str(server_binary), "replay-policy", "--trace", str(trace_path)],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stderr
    steps = json.loads(result.stdout)
    actions = np.array([step["action"] for step in steps])
    targets = np.array([step["joint_target"] for step in steps])

    action_error = np.abs(actions - golden["action_unclamped"]).max()
    assert action_error < ACTION_TOLERANCE, action_error
    # CONSTRAINT: The reference also clips to the training model's joint range; the controller's
    # own limits apply to the command later, so exclude only elements sitting on a training joint
    # limit and verify every remaining element matches TargetLeadLaw on both sides.
    lead_law = recorded["target_lead_law"]
    lead = np.minimum(
        float(lead_law["static_radians"])
        + float(lead_law["following_seconds"])
        * np.minimum(
            np.abs(golden["measured_velocities"]),
            float(lead_law["max_joint_speed"]),
        ),
        np.asarray(lead_law["load_limited_radians"]),
    )
    unclamped_target = (
        np.asarray(recorded["action_offset_radians"])
        + np.asarray(recorded["action_scale_radians"]) * golden["action_unclamped"]
    )
    station_unclipped = np.clip(
        unclamped_target,
        golden["measured_joints"] - lead,
        golden["measured_joints"] + lead,
    )
    training_mj = mujoco.MjModel.from_xml_path(str(training_model))
    joint_limits = training_mj.jnt_range[: golden["joint_target"].shape[1]]
    at_joint_limit = (golden["joint_target"] <= joint_limits[:, 0] + 1e-5) | (
        golden["joint_target"] >= joint_limits[:, 1] - 1e-5
    )
    not_joint_limited = ~at_joint_limit
    assert not_joint_limited.mean() > 0.9
    # Verify TargetLeadLaw clipping is actually exercised in the golden trace.
    assert np.any(
        (np.abs(unclamped_target - golden["joint_target"]) > 1e-5) & not_joint_limited
    )
    # CONSTRAINT: The reference computes its targets in single precision.
    reference_formula_error = np.abs(golden["joint_target"] - station_unclipped)[
        not_joint_limited
    ].max()
    assert reference_formula_error < JOINT_TARGET_TOLERANCE, reference_formula_error
    target_error = np.abs(targets - golden["joint_target"])[not_joint_limited].max()
    assert target_error < JOINT_TARGET_TOLERANCE, target_error
