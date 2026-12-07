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

use crate::job::{Job, JobContinuation};
use crate::{
    ArmRecord, GripperOpening, JointSpeed, PoseOrientation, PoseProjection, RejectionReason,
    Waypoint,
};

/// A one-time code for enrolling a controller.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ControllerPairingCode {
    #[schemars(extend("format" = "uuid"))]
    pub code: String,
}

/// A command for one arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RobotCommand {
    /// Preflight, then power the motors holding their present pose.
    #[schemars(title = "EnableCommand")]
    Enable,
    /// Approve recovery after inspecting and supporting the arm.
    #[schemars(title = "ApproveRecoveryCommand")]
    ApproveRecovery,
    /// Turn torque off where the arm is; an unsupported arm will fall.
    #[schemars(title = "DisableCommand")]
    Disable,
    /// End the active motion with outcome stopped and hold where the arm is.
    /// Anyone may send it, whoever holds the lease.
    #[schemars(title = "StopCommand")]
    Stop,
    /// Acknowledge a fault; the arm is already disabled.
    #[schemars(title = "ClearFaultCommand")]
    ClearFault,
    /// Return to the joint pose and gripper opening saved when the arm was enabled.
    #[schemars(title = "RehomeCommand")]
    Rehome,
    /// Move to joint angles, one per joint in the state's order.
    #[schemars(title = "MoveToJointsCommand")]
    MoveToJoints {
        joints: Vec<f64>,
        /// Peak joint speed in rad/s; clamped to the profile's maximum.
        #[serde(default)]
        max_joint_speed: Option<JointSpeed>,
        /// Joint acceleration cap in rad/s²; defaults to the arm profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_acceleration: Option<f64>,
        /// Joint jerk cap in rad/s³; defaults to the arm profile.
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
        /// Joint acceleration cap in rad/s²; defaults to the arm profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_acceleration: Option<f64>,
        /// Joint jerk cap in rad/s³; defaults to the arm profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
        max_joint_jerk: Option<f64>,
    },
    /// Start streaming joint destinations while the arm is holding. Send
    /// later goals to the operation's goal endpoint. The stream ends when
    /// goals stop arriving, on stop, or on a trip.
    #[schemars(title = "ServerStreamJointsCommand")]
    StreamJoints {
        joints: Vec<f64>,
        #[serde(default)]
        max_joint_speed: Option<JointSpeed>,
        /// The initial gripper target, 0 closed to 1 open, if the stream drives it.
        #[serde(default)]
        gripper_opening: Option<GripperOpening>,
    },
    /// Open or close the gripper, 0 closed to 1 open, whether the arm is holding
    /// or moving. It completes on arrival or on contact.
    #[schemars(title = "ServerSetGripperCommand")]
    SetGripper {
        opening: GripperOpening,
        /// Peak gripper speed in rad/s; uses the arm default and maximum.
        #[serde(default)]
        max_joint_speed: Option<JointSpeed>,
    },
}

/// Identifies one server process for retry and event-cursor fencing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServerInstance {
    pub id: String,
    /// Supports awaiting command outcomes with a state event sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_operation_completion: Option<bool>,
}

/// A position in one server process's retained event stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerEventCursor {
    pub server_instance_id: String,
    pub sequence: u64,
}

/// Submit one arm command with a client-generated operation identifier.
/// The server uses the identifier to recognize retries of the same submission.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandSubmissionRequest {
    /// A caller-generated UUID v4 identifying this operation.
    pub operation_id: String,
    /// The server instance the caller observed when creating this request.
    pub server_instance_id: String,
    pub arm: String,
    pub command: RobotCommand,
    /// The active lease token, when one is required for this command.
    #[serde(default)]
    pub lease_token: Option<String>,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub trace_context: Option<crate::TraceContext>,
}

/// Submit a coordinated multi-arm move with retry-safe request identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupCommandSubmissionRequest {
    /// A caller-generated UUID v4 identifying this operation.
    pub operation_id: String,
    pub server_instance_id: String,
    pub command: MoveArmsCommand,
    #[serde(default)]
    pub lease_token: Option<String>,
    #[serde(default)]
    pub expected_revisions: BTreeMap<String, u64>,
    #[serde(default)]
    pub trace_context: Option<crate::TraceContext>,
}

/// Cancel the operation identified by the route while its lease is current.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandCancellationRequest {
    pub server_instance_id: String,
    pub lease_token: String,
}

/// Update a live joint stream at its original speed.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StreamGoalUpdateRequest {
    pub server_instance_id: String,
    pub lease_token: String,
    /// Strictly increasing within this operation. Older goals cannot replace newer ones.
    pub sequence: u32,
    pub joints: Vec<f64>,
    #[serde(default)]
    pub gripper_opening: Option<GripperOpening>,
    #[serde(default)]
    pub expected_revision: Option<u64>,
}

/// Release a live job stream and hold at the braked position.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FinishStreamRequest {
    pub server_instance_id: String,
    pub lease_token: String,
}

/// Start a job under an explicit server lease.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartJobRequest {
    /// A short description of what this job should accomplish.
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_context: Option<crate::JobTraceContext>,
    pub request_id: String,
    pub server_instance_id: String,
    pub lease_token: String,
    pub job: Job,
    /// Explicit label for a human demonstration submitted under a manual lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub demonstration_label: Option<String>,
    /// Wait for the first controller admission or a terminal run failure.
    #[serde(default)]
    pub await_first_admission: bool,
    /// Best-effort image capture for this execution. Empty disables capture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capture_cameras: Vec<crate::SnapshotName>,
}

/// Continue a retained terminal execution with replacement steps for its unattempted suffix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContinueJobRequest {
    /// A short description of what this job should accomplish.
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_context: Option<crate::JobTraceContext>,
    pub request_id: String,
    pub server_instance_id: String,
    pub lease_token: String,
    pub prior_job_run_id: String,
    /// Replacement steps and fresh revision fences. The server supplies the attempted prefix.
    pub remaining: Job,
    /// Best-effort image capture for this execution. Empty disables capture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capture_cameras: Vec<crate::SnapshotName>,
}

/// Why a best-effort job image was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobImageBoundary {
    Start,
    Motion,
    Step,
    End,
}

impl std::fmt::Display for JobImageBoundary {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Start => "start",
            Self::Motion => "motion",
            Self::Step => "step",
            Self::End => "end",
        })
    }
}

/// One image requested during a job.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobCameraImage {
    pub camera: crate::SnapshotName,
    pub frame: ObservationFrame,
    pub elapsed_seconds: f64,
    pub boundary: JobImageBoundary,
}

/// Selected evidence for one execution. Image timing is measured at the server.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobCameraHistory {
    /// Remaining retention at the time the server prepared this response.
    pub expires_in_seconds: f64,
    pub images: Vec<JobCameraImage>,
    pub missed_samples: usize,
    pub truncated: bool,
}

/// Submit a server-owned compilation under current execution authority.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunCompiledJobRequest {
    /// A short description of what this job should accomplish.
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_context: Option<crate::JobTraceContext>,
    pub request_id: String,
    pub server_instance_id: String,
    pub compilation_id: String,
    pub lease_token: String,
    #[serde(default)]
    pub continuation: Option<JobContinuation>,
    #[serde(default)]
    pub expected_revisions: BTreeMap<String, u64>,
}

/// Move several arms together: every target is planned before any arm moves,
/// one refusal refuses all, and when one arm ends without completing the others
/// stop and hold. Grouped moves check modeled clearance among participating arms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveArmsCommand {
    #[schemars(schema_with = "nonempty_arm_goals")]
    pub goals: BTreeMap<String, Waypoint>,
    #[serde(default)]
    pub max_joint_speed: Option<JointSpeed>,
}

fn nonempty_arm_goals(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = <BTreeMap<String, Waypoint>>::json_schema(generator);
    schema.insert("minProperties".into(), 1.into());
    schema
}

/// Where the arm's controller would take the tool toward a pose, without moving.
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
    /// Joint acceleration cap in rad/s²; defaults to the arm profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
    pub max_joint_acceleration: Option<f64>,
    /// Joint jerk cap in rad/s³; defaults to the arm profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("exclusiveMinimum" = 0.0, "x-omit-when-none" = true))]
    pub max_joint_jerk: Option<f64>,
}

/// Independent pose candidates for one arm; identifiers are supplied by the caller.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PosePreviewBatchRequest {
    pub arm: String,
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

/// How a command was answered: accepted with its records (one per arm for
/// `move_arms`), or refused, in which case nothing moved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CommandAnswer {
    #[schemars(title = "CommandAccepted")]
    Accepted { records: Vec<ArmRecord> },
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
        records: Vec<ArmRecord>,
    },
    Cancelling {
        records: Vec<ArmRecord>,
    },
    Finished {
        records: Vec<ArmRecord>,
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
    pub records: Vec<ArmRecord>,
    /// Decimal server event sequence.
    pub state_sequence: String,
}

/// Select robot state and camera snapshots for one observation.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationRequest {
    /// With no arm selection, include every arm.
    #[serde(default)]
    pub arms: Vec<String>,
    #[serde(default)]
    pub required_cameras: Vec<crate::SnapshotName>,
    #[serde(default)]
    pub optional_cameras: Vec<crate::SnapshotName>,
    /// Wait for a selected arm to recover under the current lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<ObservationWait>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservationWait {
    pub arm: String,
    pub lease_token: String,
    /// The maximum total wait, including camera capture.
    #[schemars(range(min = 1, max = 5000))]
    pub timeout_milliseconds: u32,
}

/// One captured JPEG with its source timestamp and retrieval interval.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ObservationFrame {
    pub jpeg_base64: String,
    /// Decimal nanoseconds, encoded as text to preserve precision across SDKs.
    pub captured_at_unix_ns: Option<String>,
    pub retrieved_between_unix_seconds: [f64; 2],
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ObservationAnswer {
    ObservationCaptured {
        state: Box<crate::RobotState>,
        cameras: BTreeMap<String, ObservationFrame>,
        missing_optional_cameras: Vec<String>,
    },
    ObservationArmDisconnected {
        arm: String,
    },
    ObservationRevisionChanged {
        arm: String,
    },
    ObservationRequiredCameraUnavailable {
        camera: String,
    },
    ObservationRecoveryEnded {
        arm: String,
        mode: crate::ArmMode,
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
    fn a_command_rejects_a_nonpositive_speed_at_the_wire_boundary() {
        for speed in ["0", "-0.5"] {
            let command =
                format!(r#"{{"kind":"move_to_joints","joints":[0.0],"max_joint_speed":{speed}}}"#);
            assert!(serde_json::from_str::<RobotCommand>(&command).is_err());
        }
    }
}
