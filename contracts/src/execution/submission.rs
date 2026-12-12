use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The role attributed to a job in execution history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorRole {
    /// A model loop, started from the terminal or the agent server.
    Agent,
    /// A person driving the arms from the viewer's manual controls.
    Manual,
}

/// Context supplied by the harness alongside a job dispatch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobTraceContext {
    pub task_id: Option<String>,
    pub turn_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub trace: Option<crate::TraceContext>,
}

/// Submit a source or retained program under the current server instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitJobRunRequest {
    pub request_id: String,
    pub server_instance_id: String,
    pub purpose: String,
    pub program: crate::JobProgram,
    #[serde(default)]
    pub expected_revisions: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<crate::JobOperator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub demonstration_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_context: Option<crate::JobTraceContext>,
    #[serde(default)]
    pub await_first_admission: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capture_cameras: Vec<crate::SnapshotName>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_cameras: Vec<crate::SnapshotName>,
}

/// Submission fields retained in job history.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RecordedJobRequest {
    #[serde(flatten)]
    pub program: crate::JobProgram,
    #[serde(default)]
    pub expected_revisions: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    pub await_first_admission: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capture_cameras: Vec<crate::SnapshotName>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_cameras: Vec<crate::SnapshotName>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobSubmissionRecord {
    /// Digest of the canonical submission for replay across server restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    pub request: RecordedJobRequest,
    pub operator: Option<crate::JobOperator>,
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
