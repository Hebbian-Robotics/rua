//! The JSON bodies of the server's HTTP routes that no other contract defines.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One trace file, as `GET /traces` lists it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TraceFile {
    /// Opaque identifier for downloading this trace from the server.
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
    pub modified_unix_seconds: f64,
}

/// A camera as the media service's `GET /cameras` lists it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CameraListing {
    pub name: String,
    pub available: bool,
}

/// A configured arm and the controller that owns it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ArmDescriptor {
    pub id: String,
    pub controller_id: String,
}

/// A configured controller and its coordinated set of arms.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ControllerDescriptor {
    pub id: String,
    pub arm_ids: Vec<String>,
}

/// Configured robot and camera capabilities, independent of live arm feedback.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RobotDescription {
    pub robot: Option<String>,
    pub description: Option<String>,
    pub arms: std::collections::BTreeMap<String, RobotArmCapabilities>,
    /// An empty list means there are no cameras. Null means the inventory is unavailable.
    pub cameras: Option<Vec<CameraListing>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RobotArmCapabilities {
    pub joint_names: Vec<String>,
    pub joint_count: usize,
    pub supports_joint_moves: bool,
    pub supports_pose_moves: bool,
    pub has_gripper: bool,
}

/// Submission fields retained in job history.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordedJobRequest {
    Source {
        job: crate::Job,
        #[serde(default)]
        expected_revisions: std::collections::BTreeMap<String, u64>,
    },
    Compiled {
        compilation_id: String,
        expected_revisions: std::collections::BTreeMap<String, u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_job_run_id: Option<String>,
    },
    Continuation {
        prior_job_run_id: String,
        remaining: crate::Job,
        #[serde(default)]
        expected_revisions: std::collections::BTreeMap<String, u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobOperator {
    pub holder: crate::OperatorRole,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobSubmissionRecord {
    /// Digest of the canonical submission for replay across server restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    pub request: RecordedJobRequest,
    pub operator: Option<JobOperator>,
    pub demonstration_label: Option<String>,
    #[serde(default)]
    pub trace_context: Option<crate::JobTraceContext>,
}

/// A reference to the recording active when a run entered a saved state.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobRecordingReference {
    pub name: String,
    pub captured_unix_nano: crate::UnixNanos,
}

/// Durable submission, compilation, execution outcome, and recording references for one job run.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionTrace {
    pub run_id: String,
    pub server_instance_id: String,
    pub submitted_unix_nano: crate::UnixNanos,
    pub submission: Option<JobSubmissionRecord>,
    pub compilation: Option<crate::CompiledJob>,
    pub run: Option<crate::JobRun>,
    pub rejection: Option<String>,
    pub recordings: Vec<JobRecordingReference>,
}

/// Search durable task and job history. Text searches task descriptions,
/// reasoning summaries, operator labels, demonstration labels, and diagnostics.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HistoryQuery {
    pub text: Option<String>,
    pub task_id: Option<String>,
    pub model: Option<String>,
    pub operator: Option<crate::OperatorRole>,
    #[serde(default)]
    pub failures_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HistoryTaskMatch {
    pub task_id: String,
    pub description: Option<String>,
    pub model: Option<String>,
    pub last_event_unix_nano: crate::UnixNanos,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HistoryJobMatch {
    pub run_id: String,
    pub task_id: Option<String>,
    pub operator: Option<JobOperator>,
    pub demonstration_label: Option<String>,
    pub phase: Option<crate::JobRunPhase>,
    pub rejection: Option<String>,
    pub submitted_unix_nano: crate::UnixNanos,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HistoryMatches {
    pub tasks: Vec<HistoryTaskMatch>,
    pub jobs: Vec<HistoryJobMatch>,
    /// Further matches exist. Narrow the filters to retrieve a different set.
    pub truncated: bool,
}

/// `POST /media/camera-publish-token`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CameraPublishRequest {
    pub name: crate::CameraName,
}

/// `POST /media/phone-invites`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PhoneInviteRequest {
    /// The phone streams as `phone_<label>`.
    pub label: String,
}

/// A phone invite: scan `url` to stream the phone as `camera_name`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PhoneInvite {
    pub camera_name: String,
    pub url: String,
    pub qr_code_image: String,
}
