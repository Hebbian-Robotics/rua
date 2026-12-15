use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    AccountTokenScope, AssignWorkspaceArmRequest, ControllerDescriptor,
    UpdateWorkspaceMemberRequest, WorkspaceMembership,
};
use tokio::runtime::Handle;
use uuid::Uuid;

#[derive(Clone)]
pub enum Actor {
    Local,
    ApiToken {
        issuer: String,
        subject: String,
        scope: AccountTokenScope,
    },
    Account {
        issuer: String,
        subject: String,
        operator: bool,
        expires_at: u64,
    },
}

impl Actor {
    #[must_use]
    pub fn is_operator(&self) -> bool {
        matches!(self, Self::Local | Self::Account { operator: true, .. })
    }
    pub(crate) fn can_control(&self) -> bool {
        match self {
            Self::Local | Self::Account { .. } => true,
            Self::ApiToken { scope, .. } => *scope == AccountTokenScope::Control,
        }
    }
}

/// What one actor can see. `robots` covers every visible workspace.
#[derive(Default)]
pub struct CatalogView {
    pub workspaces: Vec<WorkspaceMembership>,
    pub arms: Vec<CatalogArm>,
    pub robots: Vec<RobotIdentity>,
}

#[derive(serde::Deserialize)]
pub struct RobotIdentity {
    pub id: String,
    pub workspace_id: String,
    pub controller_id: String,
    pub location_name: Option<String>,
    pub alias: Option<String>,
}

/// An inventory arm assigned to a workspace and installed on a controller.
pub struct CatalogArm {
    pub id: String,
    pub name: String,
    pub workspace_id: String,
    pub controller_id: String,
    /// The arm's name inside its controller's configuration.
    pub server_arm: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIdentityKind {
    Oidc,
    Extension,
}

pub struct IdentityVerifierConfiguration<'a> {
    pub name: &'a str,
    pub issuer: &'a str,
    pub audience: &'a str,
    pub cli_client_id: &'a str,
    pub options: &'a serde_json::Map<String, serde_json::Value>,
}

pub struct VerifiedWorkspaceIdentity {
    pub subject: String,
    pub expires_at: u64,
}

pub enum WorkspaceLoginProfile {
    OpenIdConnect,
    OAuthAuthorizationOrigin(reqwest::Url),
}

#[async_trait]
pub trait WorkspaceIdentityVerifier: Send + Sync {
    fn login_profile(&self) -> WorkspaceLoginProfile;

    async fn verify(
        &self,
        client: &reqwest::Client,
        token: &str,
        client_id: &str,
        allow_account_session: bool,
    ) -> anyhow::Result<Option<VerifiedWorkspaceIdentity>>;
}

pub type WorkspaceIdentityFactory =
    fn(&IdentityVerifierConfiguration<'_>) -> anyhow::Result<Arc<dyn WorkspaceIdentityVerifier>>;

pub type WorkspaceCatalogFactory =
    fn(&Handle, Option<WorkspaceIdentityKind>) -> anyhow::Result<Arc<dyn WorkspaceCatalog>>;

#[async_trait]
pub trait WorkspaceCatalog: Send + Sync {
    fn can_create(&self, actor: &Actor) -> bool;

    async fn view(
        &self,
        actor: &Actor,
        controllers: &[ControllerDescriptor],
    ) -> anyhow::Result<CatalogView>;

    async fn set_alias(
        &self,
        actor: &Actor,
        workspace: Uuid,
        robot: Uuid,
        alias: String,
    ) -> Response;

    async fn change_member_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: UpdateWorkspaceMemberRequest,
    ) -> Response;

    async fn create_workspace_as(&self, actor: &Actor, name: &str) -> Response;

    async fn assign_arm_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: AssignWorkspaceArmRequest,
    ) -> Response;
}

#[must_use]
pub fn participant_error(status: StatusCode, detail: &str) -> Response {
    (status, Json(serde_json::json!({ "detail": detail }))).into_response()
}

#[must_use]
pub fn workspace_unavailable() -> Response {
    participant_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Workspace service is unavailable",
    )
}
