pub mod userinfo;

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    AccountTokenMetadata, AccountTokenScope, AssignWorkspaceControlGroupRequest,
    ControllerDescriptor, UpdateWorkspaceMemberRequest, WorkspaceMembership,
};
use sqlx_postgres::PgConnection;
use uuid::Uuid;

#[derive(Clone)]
pub enum Actor {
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

impl Actor {
    #[must_use]
    pub fn principal(&self) -> Option<(&str, &str)> {
        match self {
            Self::Account {
                issuer, subject, ..
            }
            | Self::ApiToken {
                issuer, subject, ..
            }
            | Self::ConnectedApp {
                issuer, subject, ..
            } => Some((issuer, subject)),
            Self::Local => None,
        }
    }

    #[must_use]
    pub fn is_operator(&self) -> bool {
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
pub struct CatalogView {
    pub(crate) workspaces: Vec<WorkspaceMembership>,
    pub(crate) control_groups: Vec<CatalogControlGroup>,
    pub(crate) robots: Vec<RobotIdentity>,
}

// WHY: Spread the first periodic recheck across a burst without delaying revocation.
#[must_use]
pub fn first_recheck_delay() -> std::time::Duration {
    let offset = Uuid::new_v4().as_u64_pair().1 % 1501;
    std::time::Duration::from_millis(500 + offset)
}

#[derive(Clone, serde::Deserialize)]
pub struct RobotRoute {
    pub workspace_id: String,
    pub controller_id: String,
}

pub enum RobotLookup {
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
    OAuthAuthorizationOrigin(reqwest::Url),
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
        client_id: &str,
        allow_account_session: bool,
    ) -> anyhow::Result<Option<VerifiedWorkspaceIdentity>>;
}

pub type WorkspaceIdentityFactory =
    fn(&IdentityVerifierConfiguration<'_>) -> anyhow::Result<Arc<dyn WorkspaceIdentityVerifier>>;

pub type WorkspaceCatalogFactory =
    fn(Option<WorkspaceIdentityKind>) -> anyhow::Result<Arc<dyn WorkspaceCatalog>>;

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

    async fn identify(&self, connection: &mut PgConnection, actor: &Actor) -> anyhow::Result<()>;

    // INVARIANT: These checks admit requests. The transaction must enforce
    // authorization against current grants before committing a change.
    fn can_create(&self, actor: &Actor) -> bool;
    fn can_assign(&self, actor: &Actor) -> bool;

    async fn control_groups(
        &self,
        connection: &mut PgConnection,
    ) -> anyhow::Result<Vec<CatalogControlGroup>>;

    async fn robots(&self, connection: &mut PgConnection) -> anyhow::Result<Vec<RobotIdentity>>;

    // INVARIANT: Expose only public refusals for policy-defined SQL states.
    fn write_error(&self, _code: &str) -> Option<CatalogWriteError> {
        None
    }

    // INVARIANT: Updates and removals use the same canonical subject as sign-in.
    fn member_subject(&self, subject: &str) -> CatalogWrite<String>;

    async fn robot_access(&self, workspace: &str) -> anyhow::Result<RobotAccess>;

    // INVARIANT: A route must be visible to this principal in the same namespace.
    async fn robot_route(&self, actor: &Actor, robot: Uuid) -> anyhow::Result<RobotLookup>;
}

pub fn postgres_catalog(
    pool: sqlx_postgres::PgPool,
    policy: Arc<dyn WorkspacePolicy>,
) -> Arc<dyn WorkspaceCatalog> {
    Arc::new(crate::database::Database::scoped_postgres(
        pool,
        crate::database::PostgresScope::Catalog(policy),
    ))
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

#[async_trait]
pub trait WorkspaceCatalog: Send + Sync {
    fn can_create(&self, actor: &Actor) -> bool;

    fn can_assign(&self, actor: &Actor) -> bool;

    async fn view(
        &self,
        actor: &Actor,
        controllers: &[ControllerDescriptor],
    ) -> anyhow::Result<CatalogView>;

    // INVARIANT: Return only a robot that would be visible in this actor's catalog.
    async fn robot_route(
        &self,
        actor: &Actor,
        controllers: &[ControllerDescriptor],
        robot: Uuid,
    ) -> anyhow::Result<RobotLookup> {
        Ok(self.view(actor, controllers).await?.into_robot_route(robot))
    }

    async fn set_alias(
        &self,
        actor: &Actor,
        workspace: Uuid,
        robot: Uuid,
        alias: &str,
        controllers: &[ControllerDescriptor],
    ) -> CatalogWrite;

    async fn change_member_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: UpdateWorkspaceMemberRequest,
    ) -> CatalogWrite;

    async fn create_workspace_as(&self, actor: &Actor, name: &str) -> CatalogWrite<Uuid>;

    async fn assign_control_group_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: AssignWorkspaceControlGroupRequest,
        controllers: &[ControllerDescriptor],
    ) -> CatalogWrite;

    // WHY: A deployment can limit when a workspace uses its robots. The server asks
    // before starting a session and every minute while one is open.
    async fn robot_access(&self, _workspace: &str) -> anyhow::Result<RobotAccess> {
        Ok(RobotAccess::Allowed)
    }

    // INVARIANT: A deployment with its own catalog keeps account tokens and
    // viewer grants beside it, so a replaced server keeps both.
    fn account_tokens(&self) -> Arc<dyn AccountTokenStore>;

    // WHY: Opening a journal can require an exclusive lock. Only open it when
    // shared cameras support viewer revocation.
    fn viewer_grants(&self) -> anyhow::Result<Arc<dyn ViewerGrantJournal>>;
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct TokenOwner {
    pub issuer: String,
    pub subject: String,
}

// INVARIANT: RUA generates the secret; a store keeps only its digest.
#[derive(Clone, Debug)]
pub struct NewAccountToken {
    pub id: Uuid,
    pub owner: TokenOwner,
    pub label: String,
    pub digest: [u8; 32],
    pub scope: AccountTokenScope,
    pub lifetime_seconds: i64,
    // INVARIANT: The store refuses the token when the owner already holds this
    // many unexpired tokens, in the same transaction as the insert.
    pub active_limit: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenInsertion {
    Inserted,
    LimitReached,
}

#[async_trait]
pub trait AccountTokenStore: Send + Sync {
    async fn identify(
        &self,
        digest: [u8; 32],
    ) -> anyhow::Result<Option<(TokenOwner, AccountTokenScope)>>;

    // INVARIANT: Only unexpired tokens, soonest expiry first.
    async fn list(&self, owner: TokenOwner) -> anyhow::Result<Vec<AccountTokenMetadata>>;

    async fn insert(&self, token: NewAccountToken) -> anyhow::Result<TokenInsertion>;

    // INVARIANT: Deleting a missing token succeeds.
    async fn delete(&self, owner: TokenOwner, id: Uuid) -> anyhow::Result<()>;
}

// WHY: Viewer grants are kept until revoked, so a restarted server can revoke
// grants it issued before stopping.
#[async_trait]
pub trait ViewerGrantJournal: Send + Sync {
    async fn pending(&self) -> anyhow::Result<Vec<(String, BTreeSet<String>)>>;

    async fn record(&self, identity: String, rooms: BTreeSet<String>) -> anyhow::Result<()>;

    async fn finish(&self, identity: String) -> anyhow::Result<()>;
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
