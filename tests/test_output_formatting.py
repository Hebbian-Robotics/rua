import json
from copy import deepcopy

from hebbian_rua import (
    RobotOutput,
    default_formatter,
    full_formatter,
    render_output,
    select_output_cameras,
    summarize_output,
)
from hebbian_rua.client.contract.server_api import (
    Achieved,
    Checkpoint,
    CommandCompletion,
    CommandRecord,
    FinishedCommand,
    KnownCommandOutcome,
    RecordedMove,
)


def test_motion_summary_keeps_failure_and_achieved_pose_without_losing_raw_history() -> (
    None
):
    record = CommandRecord(
        command_id="move-1",
        label="move_to_joints",
        accepted_unix_nano="123123456789",
        checkpoints=[
            Checkpoint(
                label="start",
                measured_joints=[0.123456789],
                destination_position=None,
                destination_quaternion=None,
            )
        ],
        command=RecordedMove(
            destination_joints=[0.3],
            destination_position=None,
            destination_quaternion=None,
            joint_speed=0.5,
            synchronized_move_id=None,
            path_limited=None,
            pose_limited=None,
        ),
        phase=FinishedCommand(
            completion=CommandCompletion(
                finished_unix_nano="124123456789",
                outcome=KnownCommandOutcome.stopped_short,
                detail="Object contact",
                gripper=None,
            ),
            achieved=Achieved(
                joints=[0.123456789],
                sampled_at=124.123456789,
                joint_error_radians=None,
                joint_errors_radians=None,
                orientation=None,
                orientation_error_radians=None,
                position=None,
                position_error_meters=None,
                quaternion=None,
            ),
        ),
        trace_context=None,
    )
    raw_payload = record.model_dump(mode="json")
    original_payload = deepcopy(raw_payload)
    output = RobotOutput("result", raw_payload)
    summary = json.loads(default_formatter(output).text)
    assert summary["completion"] == {
        "outcome": "stopped_short",
        "detail": "Object contact",
    }
    assert summary["achieved"]["joints_degrees"] == [7.1]
    assert "checkpoints" not in summary
    assert "accepted_unix_nano" not in summary
    assert "command_id" not in summary
    detailed = full_formatter(output)
    assert json.loads(detailed.text)["command_id"] == "move-1"
    assert json.loads(detailed.text)["checkpoints"][0]["measured_joints"] == [
        0.123456789
    ]
    assert raw_payload == original_payload


def test_observation_summary_preserves_interlocks_cameras_and_recovery_context() -> (
    None
):
    state = {
        "control_groups": [
            {
                "profile": "test",
                "joint_names": ["shoulder"],
                "max_joint_speed": 0.5,
                "control_group": "left",
                "mode": "holding",
                "measured_joints": [0.123456789],
                "measured_joint_velocities": [0.5],
                "fixed_joint_origins": [],
                "measured_joint_efforts": [0.42],
                "contacts": {"thumb": True, "index": False},
                "interlocks": [{"kind": "control_group_disconnected"}],
                "fault": "test fault",
                "revision": 4,
                "tool": {
                    "position": [0.123456789, 0, 0],
                    "quaternion": [0, 0, 0, 1],
                    "model_points": [1, 2, 3],
                },
                "last_command": {"command_id": "old"},
            }
        ],
    }
    output = RobotOutput(
        "observation",
        state,
        selected_control_group="left",
        cameras={"table": b"jpeg", "side": b"side-jpeg"},
        notes=("Recovered connection",),
        missing_optional_cameras=("wrist",),
        camera_intervals={
            "table": (123.123456789, 123.234567891),
            "side": (124.123456789, 124.234567891),
        },
    )
    transformed = select_output_cameras(summarize_output(output), {"table"})
    assert isinstance(transformed.data, dict)
    assert transformed.data["control_groups"][0]["measured_joints"] == [0.123456789]
    summary = render_output(transformed)
    assert summary.cameras == {"table": b"jpeg"}
    assert "control_group_disconnected" in summary.text
    assert "measured_joint_velocities" not in summary.text
    assert "measured_joint_efforts" not in summary.text
    assert '"thumb":true' in summary.text
    assert '"index":false' in summary.text
    assert "test fault" in summary.text
    assert "Recovered connection" in summary.text
    assert "Optional cameras unavailable: wrist" in summary.text
    assert "123.123" in summary.text
    assert "124.123" not in summary.text
    assert '"measured_joints_degrees":[7.1]' in summary.text
    assert "model_points" not in summary.text
    assert "last_command" not in summary.text
    assert summary.text.count('"control_group":"left"') == 1
    assert "123.5" in summary.text
    detailed = full_formatter(output)
    assert "0.123456789" in detailed.text
    assert '"measured_joint_velocities": [0.5]' in detailed.text
    assert '"measured_joint_efforts": [0.42]' in detailed.text
    assert "model_points" in detailed.text
    assert detailed.cameras == {"table": b"jpeg", "side": b"side-jpeg"}
    assert "124.123456789" in detailed.text
    assert output.camera_intervals["side"] == (124.123456789, 124.234567891)
    assert state["control_groups"][0]["measured_joints"] == [0.123456789]
