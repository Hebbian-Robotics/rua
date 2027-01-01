//! Workspace inventory and assignment bodies shared by local and hosted clients.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A calibrated SO-101 on the controller computer. These are the two
/// registration documents, never paths into either computer's registry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct So101Enrollment {
    pub serial: crate::AdapterSerial,
    #[schemars(extend("maxLength" = 4096))]
    pub setup_toml: String,
    #[schemars(extend("maxLength" = 8192))]
    pub calibration_json: String,
}

/// Ask the server to allocate a controller in an administered workspace.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RobotEnrollmentRequest {
    pub name: crate::Identifier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<uuid::Uuid>,
    /// Private random ID for retrying this request from the same account.
    pub request_id: uuid::Uuid,
    /// Only accepted on a listener explicitly configured for physical SO-101 arms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub so101: Option<So101Enrollment>,
}

/// A single-use code for the robot computer. Never display or log this response.
#[derive(Serialize, Deserialize, JsonSchema)]
pub struct RobotEnrollment {
    pub name: crate::Identifier,
    pub endpoint: String,
    pub pairing_code: uuid::Uuid,
}

/// Safe diagnostics from the controller companion to the CLI during enrollment.
/// No variant carries credentials, transport messages or server-provided text.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerPairingFailure {
    HardwareUnavailable,
    ConnectionInUse,
    ConnectionExists,
    StorageUnavailable,
    SecureConnection,
    CodeRejected,
    ServiceUnavailable,
    SaveAfterRedemption,
}

impl std::fmt::Display for ControllerPairingFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::HardwareUnavailable => "Cannot verify the selected SO-101. Check the connected adapter and its local calibration.",
            Self::ConnectionInUse => "The controller connection is in use. Stop the other controller or choose another --connection-file.",
            Self::ConnectionExists => "The controller connection already exists. Choose a new --connection-file.",
            Self::StorageUnavailable => "Cannot prepare the controller connection file. Check the directory and its permissions.",
            Self::SecureConnection => "Cannot establish a secure controller connection. Check the endpoint and its TLS certificate.",
            Self::CodeRejected => "The server rejected the pairing code. It may have expired or already been used.",
            Self::ServiceUnavailable => "The controller pairing service is unavailable. Retry the same command within 15 minutes.",
            Self::SaveAfterRedemption => "The pairing code was redeemed but the connection could not be saved. Contact the server operator.",
        })
    }
}

/// A workspace available to the current operator.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceSummary {
    pub id: String,
    pub name: String,
}

/// The current operator's access within a workspace.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRole {
    Admin,
    Member,
}

/// A workspace together with the current operator's role.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceMembership {
    pub workspace: WorkspaceSummary,
    pub role: WorkspaceRole,
}

/// The workspaces the current operator can access.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceMemberships {
    pub workspaces: Vec<WorkspaceMembership>,
}

/// All visible workspace memberships, including empty workspaces, and their assigned control groups.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceAssignments {
    pub workspaces: Vec<WorkspaceMembership>,
    pub control_groups: Vec<WorkspaceControlGroup>,
}

/// Create a workspace with a display name.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateWorkspaceRequest {
    pub name: String,
}

/// The stable ID of the newly created workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateWorkspaceResponse {
    pub workspace_id: String,
}

/// The access change requested by a workspace administrator.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MembershipChange {
    Admin,
    Member,
    Remove,
}

/// Address a member by subject within the administrator's identity provider.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateWorkspaceMemberRequest {
    pub subject: String,
    pub role: MembershipChange,
}

/// A control group assigned to a workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceControlGroup {
    pub id: String,
    pub name: String,
    pub workspace_id: String,
    /// The robot this control group belongs to. None while the robot's control groups span workspaces
    /// or its controller is not installed.
    pub robot_id: Option<String>,
}

/// The control groups assigned to one workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceControlGroups {
    pub control_groups: Vec<WorkspaceControlGroup>,
}

/// Move a control group to the workspace identified by the request path.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignWorkspaceControlGroupRequest {
    pub control_group_id: String,
}

/// Confirms that the control group is assigned to the requested workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AssignWorkspaceControlGroupResponse {
    pub assigned: bool,
}

/// A robot: one controller and all of its authorized devices, as seen by one
/// workspace member. Its operations are served under `/v1/robots/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Robot {
    /// Stable across changes to the robot's alias, location or installed control group hardware.
    pub id: String,
    pub workspace_id: String,
    pub alias: Option<String>,
    pub location_name: Option<String>,
    pub control_groups: Vec<RobotControlGroup>,
    /// None if the media inventory could not be observed.
    pub cameras: Option<Vec<crate::CameraListing>>,
    pub readiness: RobotReadiness,
    /// Job reservations are acquired atomically by submission. This is a snapshot.
    pub reservation: RobotReservation,
    /// Whether this credential has control scope in addition to read access.
    pub can_control: bool,
}

/// An installed device and its role inside one robot's commands.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RobotControlGroup {
    pub id: String,
    pub name: String,
    pub role: String,
    pub capabilities: Option<crate::RobotControlGroupCapabilities>,
    pub mode: Option<crate::ControlGroupMode>,
    /// The server measures elapsed time without relying on the client's clock.
    pub feedback_age_ms: Option<u64>,
    pub feedback_fresh: bool,
}

/// Availability of the whole coordinated robot, independent of the caller's permissions.
/// Only commandable groups need enabling. A robot can be ready for observation alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RobotReadiness {
    Offline,
    Maintenance,
    Blocked,
    Busy,
    Disabled,
    Ready,
}

/// A job reserves the participating motion resources until execution settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RobotReservation {
    Unknown,
    Available,
    Reserved,
}

/// A personal name scoped to a workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetRobotAliasRequest {
    pub alias: String,
}

/// The personal name saved for this workspace robot.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RobotAlias {
    pub robot_id: String,
    pub alias: String,
}

/// Identity verified by the server for the current request.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum AccountStatus {
    Session {
        issuer: String,
        subject: String,
        /// Access token expiration as Unix epoch seconds.
        expires_at: u64,
    },
    ApiToken {
        issuer: String,
        subject: String,
        scope: AccountTokenScope,
    },
}

/// Permissions granted by an account API token.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccountTokenScope {
    Read,
    Control,
}

impl AccountTokenScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Control => "control",
        }
    }
}

/// Request to issue a token for the signed-in account.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateAccountTokenRequest {
    pub label: String,
    pub scope: AccountTokenScope,
}

/// Newly issued token. The secret is returned only at creation.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CreatedAccountToken {
    pub id: String,
    pub token: String,
}

/// Metadata for a token owned by the signed-in account.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AccountTokenMetadata {
    pub id: String,
    pub label: String,
    pub scope: AccountTokenScope,
    /// Expiration as Unix epoch seconds.
    pub expires_at: i64,
}

/// Active tokens owned by the signed-in account.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AccountTokens {
    pub tokens: Vec<AccountTokenMetadata>,
}

/// Result of revoking a token owned by the signed-in account.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RevokeAccountTokenResponse {
    pub revoked: bool,
}

/// Which listed robot a caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RobotWanted<'a> {
    /// The list must hold exactly one robot.
    Only,
    /// A robot ID in the canonical form `GET /v1/robots` lists.
    Id(&'a str),
    /// A personal alias or location name.
    Alias(&'a str),
}

/// Why no single listed robot was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RobotSelectionFailure {
    NoneAvailable,
    NoMatch,
    SeveralMatch,
}

/// Choose the wanted robot from the robots the caller can use.
///
/// # Errors
/// No robot, or more than one, matches.
pub fn select_robot<'a>(
    robots: &'a [Robot],
    wanted: RobotWanted<'_>,
) -> Result<&'a Robot, RobotSelectionFailure> {
    let mut matching = robots.iter().filter(|robot| match wanted {
        RobotWanted::Only => true,
        RobotWanted::Id(id) => robot.id == id,
        RobotWanted::Alias(alias) => {
            robot.alias.as_deref() == Some(alias) || robot.location_name.as_deref() == Some(alias)
        }
    });
    match (matching.next(), matching.next(), wanted) {
        (Some(robot), None, _) => Ok(robot),
        (None, _, RobotWanted::Only) => Err(RobotSelectionFailure::NoneAvailable),
        (None, _, _) => Err(RobotSelectionFailure::NoMatch),
        (Some(_), Some(_), _) => Err(RobotSelectionFailure::SeveralMatch),
    }
}

/// Client-reported time until response headers arrived, in milliseconds.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientTiming {
    #[schemars(range(max = 600_000))]
    pub elapsed_ms: u32,
}
