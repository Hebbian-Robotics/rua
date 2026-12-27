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

/// A configured controller and its coordinated set of control groups.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ControllerDescriptor {
    pub id: String,
    pub control_group_ids: Vec<String>,
    /// The robot the controller currently runs, when robots are recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub robot_id: Option<String>,
}

/// Configured robot and camera capabilities, independent of live control group feedback.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RobotDescription {
    pub control_groups: std::collections::BTreeMap<String, RobotControlGroupCapabilities>,
    /// An empty list means there are no cameras. Null means the inventory is unavailable.
    pub cameras: Option<Vec<CameraListing>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RobotControlGroupCapabilities {
    /// Profile name for this group, absent for a bare controller configuration.
    pub profile: Option<String>,
    pub description: Option<String>,
    pub joint_names: Vec<String>,
    pub joint_count: usize,
    /// Unit configured for this group's joint efforts, when known before feedback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_unit: Option<crate::EffortUnit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_space: Option<crate::CommandSpace>,
    pub supports_joint_moves: bool,
    pub supports_pose_moves: bool,
    /// None when the group has no gripper. Only a commandable gripper accepts job targets.
    pub gripper_access: Option<crate::PlantAccess>,
}

impl RobotControlGroupCapabilities {
    #[must_use]
    pub fn supports_motion(&self) -> bool {
        self.command_space.is_some()
            || self.supports_joint_moves
            || self.supports_pose_moves
            || self.gripper_access == Some(crate::PlantAccess::Commandable)
    }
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
    /// Only runs, and tasks with runs or events, recorded for this robot.
    pub robot_id: Option<crate::RobotId>,
    /// Only runs and tasks from any of these sessions. Omit it to search everything.
    pub session_ids: Option<Vec<crate::SessionId>>,
    /// Only runs submitted, and tasks with events received, at or after this time.
    pub from_unix_nano: Option<crate::UnixNanos>,
    /// Only runs submitted, and tasks with events received, before this time.
    pub until_unix_nano: Option<crate::UnixNanos>,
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
    pub operator: Option<crate::JobOperator>,
    pub demonstration_label: Option<String>,
    pub phase: Option<crate::JobRunPhase>,
    pub rejection: Option<String>,
    pub submitted_unix_nano: crate::UnixNanos,
    /// The robot the controller was when the run was admitted. Runs from before
    /// robots were recorded have none.
    pub robot_id: Option<crate::RobotId>,
    /// The session the run was submitted in. Runs from before sessions have none.
    pub session_id: Option<crate::SessionId>,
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

/// `POST /media/camera-invites`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CameraInviteRequest {
    /// The browser streams as `<label>`.
    pub label: String,
}

/// Private browser camera invite. The link, QR image and manual credentials grant publishing access.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CameraInvite {
    pub camera_name: String,
    pub url: String,
    pub qr_code_image: String,
    /// `LiveKit` server address for manual setup.
    pub server_url: String,
    /// Publishing token for the same camera and room as the invite link.
    pub token: String,
}
