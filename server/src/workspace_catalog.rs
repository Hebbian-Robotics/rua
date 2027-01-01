pub mod userinfo;

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{AccountTokenScope, WorkspaceMembership};
use sqlx_postgres::PgConnection;
use uuid::Uuid;

#[derive(Clone)]
pub(crate) enum Actor {
    // INVARIANT: Local identifies the instance operator, not the peer address.
    // With --allow-unauthenticated remote callers share this identity.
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
    // INVARIANT: An app the account holder connected can use their robots. It never
    // has operator access and cannot manage the account, its members or recordings.
    ConnectedApp {
        issuer: String,
        subject: String,
        app: ConnectedApp,
        expires_at: u64,
    },
}

// INVARIANT: The identity provider accepted this self-registered app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedApp {
    pub client_id: String,
    // INVARIANT: Shown in history as the app that acted. A provider derives it
    // from evidence it checked, never from a name the app chose alone.
    pub name: String,
}

#[derive(Clone, Copy)]
pub struct Principal<'a> {
    pub issuer: &'a str,
    pub subject: &'a str,
}

impl Actor {
    #[must_use]
    pub(crate) fn principal(&self) -> Option<Principal<'_>> {
        match self {
            Self::Account {
                issuer, subject, ..
            }
            | Self::ApiToken {
                issuer, subject, ..
            }
            | Self::ConnectedApp {
                issuer, subject, ..
            } => Some(Principal { issuer, subject }),
            Self::Local => None,
        }
    }

    pub(crate) fn alias_owner(&self) -> Principal<'_> {
        self.principal().unwrap_or(Principal {
            issuer: "",
            subject: "",
        })
    }

    #[must_use]
    pub(crate) fn is_operator(&self) -> bool {
        matches!(self, Self::Local | Self::Account { operator: true, .. })
    }
    pub(crate) fn can_control(&self) -> bool {
        match self {
            Self::Local | Self::Account { .. } | Self::ConnectedApp { .. } => true,
            Self::ApiToken { scope, .. } => *scope == AccountTokenScope::Control,
        }
    }
}

// INVARIANT: `robots` covers every visible workspace.
#[derive(Default)]
pub(crate) struct CatalogView {
    pub(crate) workspaces: Vec<WorkspaceMembership>,
    pub(crate) control_groups: Vec<CatalogControlGroup>,
    pub(crate) robots: Vec<RobotIdentity>,
}

// WHY: Spread the first periodic recheck across a burst without delaying revocation.
#[must_use]
pub(crate) fn first_recheck_delay() -> std::time::Duration {
    let offset = Uuid::new_v4().as_u64_pair().1 % 1501;
    std::time::Duration::from_millis(500 + offset)
}

#[derive(Clone, serde::Deserialize)]
pub struct RobotRoute {
    pub workspace_id: String,
    pub controller_id: String,
}

pub(crate) enum RobotLookup {
    Found(RobotRoute),
    // WHY: A catalog-backed miss already has the assignments needed to check retirement.
    Missing(Option<CatalogView>),
}

impl CatalogView {
    // INVARIANT: An assignment or identity alone never grants workspace membership.
    #[must_use]
    pub fn new(
        workspaces: Vec<WorkspaceMembership>,
        mut control_groups: Vec<CatalogControlGroup>,
        mut robots: Vec<RobotIdentity>,
    ) -> Self {
        let visible: HashSet<_> = workspaces
            .iter()
            .map(|membership| membership.workspace.id.as_str())
            .collect();
        control_groups.retain(|group| visible.contains(group.workspace_id.as_str()));
        robots.retain(|robot| visible.contains(robot.workspace_id.as_str()));
        Self {
            workspaces,
            control_groups,
            robots,
        }
    }

    pub(crate) fn into_robot_route(mut self, robot: Uuid) -> RobotLookup {
        let id = robot.to_string();
        let Some(index) = self.robots.iter().position(|entry| entry.id == id) else {
            return RobotLookup::Missing(Some(self));
        };
        let entry = self.robots.swap_remove(index);
        RobotLookup::Found(RobotRoute {
            workspace_id: entry.workspace_id,
            controller_id: entry.controller_id,
        })
    }
}

#[derive(serde::Deserialize)]
pub struct RobotIdentity {
    pub id: String,
    pub workspace_id: String,
    pub controller_id: String,
    pub location_name: Option<String>,
    pub alias: Option<String>,
}

pub struct CatalogControlGroup {
    pub id: String,
    pub name: String,
    pub workspace_id: String,
    pub controller_id: String,
    pub server_control_group: String,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignInClient {
    FirstParty,
    ConnectedApp(ConnectedApp),
}

pub struct VerifiedWorkspaceIdentity {
    pub subject: String,
    pub expires_at: u64,
    pub client: SignInClient,
}

pub enum WorkspaceLoginProfile {
    OpenIdConnect,
    OAuth {
        authorization_endpoint: reqwest::Url,
        token_endpoint: reqwest::Url,
    },
}

#[async_trait]
pub trait WorkspaceIdentityVerifier: Send + Sync {
    fn login_profile(&self) -> WorkspaceLoginProfile;

    // WHY: The server tells MCP apps to sign in with the issuer only when the
    // verifier can recognize them. Otherwise they use an account API token.
    fn accepts_connected_apps(&self) -> bool {
        false
    }

    async fn verify(
        &self,
        client: &reqwest::Client,
        token: &str,
    ) -> anyhow::Result<Option<VerifiedWorkspaceIdentity>>;
}

pub type WorkspaceIdentityFactory =
    fn(&IdentityVerifierConfiguration<'_>) -> anyhow::Result<Arc<dyn WorkspaceIdentityVerifier>>;

pub type WorkspaceCatalogFactory =
    fn(Option<WorkspaceIdentityKind>) -> anyhow::Result<PostgresCatalog>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RobotAccess {
    Allowed,
    // INVARIANT: Clients show this message unchanged.
    Refused(String),
}

// INVARIANT: The server owns the transaction. The policy binds its permissions
// and supplies the inventory visible to the caller on that same connection.
#[async_trait]
pub trait WorkspacePolicy: Send + Sync {
    // INVARIANT: The viewer recovery lock and the catalog use the same namespace.
    fn namespace(&self) -> &str;

    async fn begin(&self, connection: &mut PgConnection) -> anyhow::Result<()>;

    async fn identify(
        &self,
        connection: &mut PgConnection,
        principal: Principal<'_>,
    ) -> anyhow::Result<()>;

    // INVARIANT: Expose only public refusals for policy-defined SQL states.
    fn write_error(&self, _code: &str) -> Option<CatalogWriteError> {
        None
    }

    // INVARIANT: Updates and removals use the same canonical subject as sign-in.
    fn member_subject(&self, subject: &str) -> CatalogWrite<String>;

    async fn robot_access(&self, workspace: &str) -> anyhow::Result<RobotAccess>;
}

// INVARIANT: A catalog authorizes each write in the transaction before
// revealing whether an assignment target exists, including offline arms.
pub enum WorkspaceAuthority {
    InstanceOperators,
    Catalog(Arc<dyn CatalogInventory>),
}

#[async_trait]
pub trait CatalogInventory: Send + Sync {
    async fn control_groups(
        &self,
        connection: &mut PgConnection,
    ) -> anyhow::Result<Vec<CatalogControlGroup>>;

    async fn robots(&self, connection: &mut PgConnection) -> anyhow::Result<Vec<RobotIdentity>>;

    // INVARIANT: A route must be visible to this principal in the same namespace.
    async fn robot_route(
        &self,
        principal: Principal<'_>,
        robot: Uuid,
    ) -> anyhow::Result<Option<RobotRoute>>;
}

pub struct PostgresCatalog {
    pub pool: sqlx_postgres::PgPool,
    pub policy: Arc<dyn WorkspacePolicy>,
    pub authority: WorkspaceAuthority,
}

pub type CatalogWrite<T = ()> = Result<T, CatalogWriteError>;

// INVARIANT: Clients see the refusal message. Never include database errors or secrets.
#[derive(Debug)]
pub enum CatalogWriteError {
    Invalid(&'static str),
    Forbidden(&'static str),
    NotFound(&'static str),
    Conflict(&'static str),
    Unavailable,
}

impl IntoResponse for CatalogWriteError {
    fn into_response(self) -> Response {
        match self {
            Self::Invalid(message) => participant_error(StatusCode::BAD_REQUEST, message),
            Self::Forbidden(message) => participant_error(StatusCode::FORBIDDEN, message),
            Self::NotFound(message) => participant_error(StatusCode::NOT_FOUND, message),
            Self::Conflict(message) => participant_error(StatusCode::CONFLICT, message),
            Self::Unavailable => workspace_unavailable(),
        }
    }
}

#[must_use]
pub(crate) fn participant_error(status: StatusCode, detail: &str) -> Response {
    (status, Json(serde_json::json!({ "detail": detail }))).into_response()
}

#[must_use]
pub(crate) fn workspace_unavailable() -> Response {
    participant_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Workspace service is unavailable",
    )
}
