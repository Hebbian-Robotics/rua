//! The client-level API: the commands clients and models send and the state
//! they read, over HTTP and its event stream. These types are the only
//! definition; `hebbian-rua-server schema --openapi` carries them, and the Python
//! client's and the viewer's types are generated from that.
//!
//! Units are SI (metres, radians, seconds); poses are in the server's world
//! frame. A pose takes a position and an orientation: an approach direction with
//! a jaw yaw in radians, or a raw `[x, y, z, w]` quaternion. To keep the tool's
//! orientation, send its current quaternion from the state.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    ControlGroupRecord, GripperOpening, JointSpeed, ObservationFrame, PoseOrientation,
    PoseProjection, RejectionReason, Waypoint,
};

/// A one-time code for enrolling a controller.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ControllerPairingCode {
    #[schemars(extend("format" = "uuid"))]
    pub code: String,
}

/// An immediate control for one control group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlCommand {
    /// Preflight, then power the motors holding their present pose.
    #[schemars(title = "EnableControl")]
    Enable,
    /// Approve recovery after inspecting and supporting the control group.
    #[schemars(title = "ApproveRecoveryControl")]
    ApproveRecovery,
    /// Stop and release power. Joint and pose groups first return home and stay
    /// powered if that fails. Planar, scalar and binary groups release in place.
    #[schemars(title = "DisableControl")]
    Disable {
        /// Turn torque off where the control group is. An unsupported control group will fall.
        #[serde(default)]
        immediately: bool,
    },
    /// End the active motion with outcome stopped and hold where the control group is.
    #[schemars(title = "StopControl")]
    Stop,
    /// Acknowledge a fault; the control group is already disabled.
    #[schemars(title = "ClearFaultControl")]
    ClearFault,
}

/// A command for one control group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RobotCommand {
    /// Preflight, then power the motors holding their present pose.
    #[schemars(title = "EnableCommand")]
    Enable,
    /// Approve recovery after inspecting and supporting the control group.
    #[schemars(title = "ApproveRecoveryCommand")]
    ApproveRecovery,
    /// Stop and release power. Joint and pose groups first return home and stay
    /// powered if that fails. Planar, scalar and binary groups release in place.
    #[schemars(title = "DisableCommand")]
    Disable {
        /// Turn torque off where the control group is. An unsupported control group will fall.
        #[serde(default)]
        immediately: bool,
    },
    /// End the active motion with outcome stopped and hold where the control group is.
    #[schemars(title = "StopCommand")]
    Stop,
    /// Acknowledge a fault; the control group is already disabled.
    #[schemars(title = "ClearFaultCommand")]
    ClearFault,
    /// Return to the joint pose and gripper opening saved when the control group was enabled.
    #[schemars(title = "RehomeCommand")]
    Rehome,
    /// Move to joint angles, one per joint in the state's order.
    #[schemars(title = "MoveToJointsCommand")]
    MoveToJoints {
        joints: Vec<f64>,
        /// Peak joint speed in rad/s; clamped to the profile's maximum.
        #[serde(default)]
        max_joint_speed: Option<JointSpeed>,
        /// Joint acceleration cap in rad/s²; defaults to the control group profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_acceleration: Option<f64>,
        /// Joint jerk cap in rad/s³; defaults to the control group profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_jerk: Option<f64>,
    },
    /// Move the tool to a world position and orientation.
    #[schemars(title = "MoveToPoseCommand")]
    MoveToPose {
        position: [f64; 3],
        orientation: PoseOrientation,
        #[serde(default)]
        max_joint_speed: Option<JointSpeed>,
        /// Joint acceleration cap in rad/s²; defaults to the control group profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_acceleration: Option<f64>,
        /// Joint jerk cap in rad/s³; defaults to the control group profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_jerk: Option<f64>,
    },
    /// Open or close the gripper, 0 closed to 1 open, whether the control group is holding
    /// or moving. It completes on arrival or on contact.
    #[schemars(title = "ServerSetGripperCommand")]
    SetGripper {
        opening: GripperOpening,
        /// Peak gripper speed in rad/s; uses the control group default and maximum.
        #[serde(default)]
        max_joint_speed: Option<JointSpeed>,
    },
}

/// Identifies one server process for retry and event-cursor fencing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerInstance {
    pub id: String,
}

/// Identifies the server release and its source commit, when available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServerVersion {
    pub version: String,
    pub commit: Option<String>,
    /// Source commit embedded in the executable at compile time.
    pub binary_commit: Option<String>,
}

/// Optional features configured for this server or controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServerCapabilities {
    /// Whether the remote camera service is enabled.
    pub remote_cameras: bool,
    /// Whether the server is configured to capture new recordings.
    pub recording: bool,
    /// Whether every session must be recorded.
    #[serde(default)]
    pub recording_required: bool,
}

/// A position in one server process's retained event stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerEventCursor {
    pub server_instance_id: String,
    pub sequence: u64,
}

/// A replaceable tool target in the same coordinates as a job pose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LivePose {
    pub position: [f64; 3],
    pub orientation: Option<PoseOrientation>,
}

/// Transient input to an interactive job. Each new target supersedes earlier ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum JobInput {
    Target { sequence: u32, target: LivePose },
    Hold { sequence: u32 },
    Finish,
}

/// Submit one control group command with a client-generated operation identifier.
/// The server uses the identifier to recognize retries of the same submission.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandSubmissionRequest {
    /// A caller-generated UUID v4 identifying this operation.
    pub operation_id: String,
    /// The server instance the caller observed when creating this request.
    pub server_instance_id: String,
    pub control_group: String,
    pub command: ControlCommand,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub trace_context: Option<crate::TraceContext>,
}

/// Move several control groups together: every target is planned before any control group moves,
/// one refusal refuses all, and when one control group ends without completing the others
/// stop and hold. Grouped moves check modeled clearance among participating control groups.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveControlGroupsCommand {
    #[schemars(schema_with = "nonempty_control_group_goals")]
    pub goals: BTreeMap<String, Waypoint>,
    #[serde(default)]
    pub max_joint_speed: Option<JointSpeed>,
}

fn nonempty_control_group_goals(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = <BTreeMap<String, Waypoint>>::json_schema(generator);
    schema.insert("minProperties".into(), 1.into());
    schema
}

/// Where the group's controller would take the tool toward a pose, without moving.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewPose {
    pub position: [f64; 3],
    /// None leaves the orientation to the solver.
    #[serde(default)]
    pub orientation: Option<PoseOrientation>,
    /// Requested peak joint speed in rad/s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_joint_speed: Option<JointSpeed>,
    /// Joint acceleration cap in rad/s²; defaults to the control group profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
    pub max_joint_acceleration: Option<f64>,
    /// Joint jerk cap in rad/s³; defaults to the control group profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
    pub max_joint_jerk: Option<f64>,
}

/// Independent pose candidates for one control group; identifiers are supplied by the caller.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PosePreviewBatchRequest {
    pub control_group: String,
    /// At least one independent candidate.
    #[schemars(length(min = 1))]
    pub poses: Vec<PosePreviewCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PosePreviewCandidate {
    /// A caller-generated UUID v4, unique within the batch.
    pub id: String,
    /// Optional human-readable context, echoed with the answer.
    #[serde(default)]
    pub label: Option<String>,
    pub pose: PreviewPose,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PosePreviewBatchResponse {
    /// One answer per candidate, in request order.
    pub results: Vec<PosePreviewCandidateResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PosePreviewCandidateResult {
    pub id: String,
    pub label: Option<String>,
    pub answer: PreviewAnswer,
}

/// How a command was answered: accepted with its records (one per control group for
/// `move_control_groups`), or refused, in which case nothing moved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CommandAnswer {
    #[schemars(title = "CommandAccepted")]
    Accepted { records: Vec<ControlGroupRecord> },
    #[schemars(title = "CommandRefused")]
    Refused {
        reason: RejectionReason,
        detail: String,
    },
}

/// Server-owned progress of one operation.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OperationStatus {
    Pending,
    Active {
        records: Vec<ControlGroupRecord>,
    },
    Finished {
        records: Vec<ControlGroupRecord>,
    },
    Refused {
        reason: RejectionReason,
        detail: String,
    },
    CancelledBeforeAdmission,
    OutcomeUnknown {
        detail: String,
    },
}

/// A terminal operation outcome and the event sequence of the state that reflects it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OperationCompletion {
    pub records: Vec<ControlGroupRecord>,
    /// Decimal server event sequence.
    pub state_sequence: String,
}

/// Select robot state and camera snapshots for one observation.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationRequest {
    /// With no control group selection, include every control group.
    #[serde(default)]
    pub control_groups: Vec<String>,
    #[serde(default)]
    pub required_cameras: Vec<crate::SnapshotName>,
    #[serde(default)]
    pub optional_cameras: Vec<crate::SnapshotName>,
    /// Wait for a selected control group and required cameras to recover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<ObservationWait>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationWait {
    pub control_group: String,
    /// The maximum total wait, including camera capture.
    #[schemars(range(min = 1, max = 5000))]
    pub timeout_milliseconds: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ObservationAnswer {
    ObservationCaptured {
        state: Box<crate::RobotState>,
        cameras: BTreeMap<String, ObservationFrame>,
        missing_optional_cameras: Vec<String>,
    },
    ObservationControlGroupDisconnected {
        control_group: String,
    },
    ObservationRevisionChanged {
        control_group: String,
    },
    ObservationRequiredCameraUnavailable {
        camera: String,
    },
    ObservationRecoveryEnded {
        control_group: String,
        mode: crate::ControlGroupMode,
    },
    ObservationWaitTimedOut,
}

/// How a preview was answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PreviewAnswer {
    #[schemars(title = "PreviewProjected")]
    Projected { projection: Box<PoseProjection> },
    #[schemars(title = "PreviewRefused")]
    Refused {
        reason: RejectionReason,
        detail: String,
    },
}

#[cfg(test)]
mod motion_value_tests {
    use super::*;

    #[test]
    fn command_submission_accepts_controls_and_rejects_motion() {
        let mut submission = serde_json::json!({
            "operation_id": "operation",
            "server_instance_id": "server",
            "control_group": "arm",
            "command": {"kind": "stop"},
        });
        let request =
            serde_json::from_value::<CommandSubmissionRequest>(submission.clone()).unwrap();
        assert_eq!(request.command, ControlCommand::Stop);
        submission["command"] = serde_json::json!({"kind": "move_to_joints", "joints": [0.0]});
        assert!(serde_json::from_value::<CommandSubmissionRequest>(submission).is_err());
    }

    #[test]
    fn a_command_rejects_a_nonpositive_speed_at_the_wire_boundary() {
        for speed in ["0", "-0.5"] {
            let command =
                format!(r#"{{"kind":"move_to_joints","joints":[0.0],"max_joint_speed":{speed}}}"#);
            assert!(serde_json::from_str::<RobotCommand>(&command).is_err());
        }
    }
}
