//! Workspace inventory and assignment bodies shared by local and hosted clients.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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

/// An arm's assignment to an accessible workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceArmAssignment {
    pub id: String,
    pub name: String,
    pub workspace_id: String,
    /// The controller currently serving this arm, if installed and accessible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_id: Option<String>,
}

/// Arms assigned to the current operator's accessible workspaces.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceArmAssignments {
    pub arms: Vec<WorkspaceArmAssignment>,
}

/// Move an arm to the workspace identified by the request path.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignWorkspaceArmRequest {
    pub arm_id: String,
}

/// Confirms that the arm is assigned to the requested workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AssignWorkspaceArmResponse {
    pub assigned: bool,
}

/// A controller and all of its authorized devices, as seen by one workspace member.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceRobot {
    /// Stable across changes to the robot's alias, location or installed arm hardware.
    pub id: String,
    pub workspace_id: String,
    pub controller_id: String,
    /// A local server can run several controllers together at its root API.
    /// In that case the service exposes all of their arms and job reservations.
    pub shared_runtime: bool,
    pub alias: Option<String>,
    pub location_name: Option<String>,
    pub arms: Vec<WorkspaceRobotArm>,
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
pub struct WorkspaceRobotArm {
    pub id: String,
    pub name: String,
    pub role: String,
    pub capabilities: Option<crate::RobotArmCapabilities>,
    pub mode: Option<crate::ArmMode>,
    /// The server measures elapsed time without relying on the client's clock.
    pub feedback_age_ms: Option<u64>,
    pub feedback_fresh: bool,
}

/// Availability of the whole coordinated robot, independent of the caller's permissions.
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

/// Permissions granted by an account API token.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccountTokenScope {
    Read,
    Control,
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
