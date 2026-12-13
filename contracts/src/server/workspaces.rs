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

/// An arm's assignment to an accessible workspace.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceArmAssignment {
    pub id: String,
    pub name: String,
    pub workspace_id: String,
    /// The local server includes the controller ID. Hosted discovery may resolve it separately.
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
