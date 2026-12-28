use hebbian_contracts::RobotId;
use hebbian_rua_server::workspace_catalog::{AccountTokenStore, ViewerGrantJournal};
mod access;
mod catalog;
mod identity;
mod live;
mod mcp;
mod recordings;
mod robots;
mod routes;
mod session_limits;
mod tokens;
mod viewers;

use crate::workspace_catalog::{
    Actor, CatalogControlGroup, CatalogView, RobotIdentity, WorkspaceCatalogFactory,
    workspace_unavailable,
};
pub(super) use catalog::Catalog;
use identity::Provider as WorkspaceIdentityProvider;

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State};
use axum::http::{StatusCode, header, uri::Authority};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use hebbian_contracts::{
    AssignWorkspaceControlGroupRequest, ControllerDescriptor, CreateWorkspaceRequest,
    MembershipChange, UpdateWorkspaceMemberRequest, WorkspaceAssignments, WorkspaceControlGroup,
    WorkspaceControlGroups, WorkspaceMembership, WorkspaceMemberships, WorkspaceRole,
    WorkspaceSummary,
};
use rusqlite::{Connection, params};
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::{Directory, participant_error};

pub(super) enum Access {
    // INVARIANT: Without an identity provider, only callers on this computer may
    // connect, and each acts as the instance operator.
    LocalOperator { address: SocketAddr },
    SharedIdentity(Box<WorkspaceIdentityProvider>),
}

impl Access {
    pub(super) fn from_environment(
        address: SocketAddr,
        factory: Option<crate::workspace_catalog::WorkspaceIdentityFactory>,
    ) -> Result<Self> {
        if let Some(provider) = WorkspaceIdentityProvider::from_environment(address, factory)? {
            return Ok(Self::SharedIdentity(Box::new(provider)));
        }
        anyhow::ensure!(
            address.ip().to_canonical().is_loopback(),
            "Without workspace identity the server accepts only this computer. Bind \
             --http-address to a loopback address, or set RUA_WORKSPACE_OIDC_CONFIG to share it"
        );
        Ok(Self::LocalOperator { address })
    }

    fn identity(&self) -> Option<&WorkspaceIdentityProvider> {
        match self {
            Self::LocalOperator { .. } => None,
            Self::SharedIdentity(provider) => Some(provider),
        }
    }
}

pub(super) fn configured_catalog(
    runtime: &tokio::runtime::Handle,
    access: &Access,
    factory: Option<WorkspaceCatalogFactory>,
) -> Result<WorkspaceStores> {
    let identity = access.identity();
    let Some(factory) = factory else {
        // INVARIANT: A server without a catalog extension must never activate a different authorization store.
        match std::env::var("RUA_WORKSPACE_CATALOG").as_deref() {
            Ok("built-in") | Err(std::env::VarError::NotPresent) => {}
            _ => anyhow::bail!("This server launcher only supports the built-in workspace catalog"),
        }
        return Ok(WorkspaceStores::built_in());
    };
    let external = factory(runtime, identity.map(WorkspaceIdentityProvider::kind))?;
    let tokens = external.account_tokens();
    runtime.block_on(tokens::move_local_tokens(database(), tokens.as_ref()))?;
    Ok(WorkspaceStores {
        tokens: external.account_tokens(),
        viewer_grants: Some(external.viewer_grants()),
        catalog: Catalog::external(external),
    })
}

const DEFAULT_WORKSPACE: Uuid = Uuid::from_u128(0xfaef_996c_61c5_41f2_a47c_a075_54dd_05b0);

pub(super) struct WorkspaceStores {
    catalog: Catalog,
    tokens: Arc<dyn AccountTokenStore>,
    // INVARIANT: None keeps viewer grants in a file beside the local database.
    viewer_grants: Option<Arc<dyn ViewerGrantJournal>>,
}

impl WorkspaceStores {
    pub(super) fn viewer_grants(&self) -> Option<Arc<dyn ViewerGrantJournal>> {
        self.viewer_grants.clone()
    }

    pub(super) fn adoption(&self) -> Adoption {
        Adoption(self.catalog.clone())
    }

    fn built_in() -> Self {
        let database = database();
        Self {
            catalog: Catalog::built_in(database.clone()),
            tokens: Arc::new(tokens::BuiltInAccountTokens(database)),
            viewer_grants: None,
        }
    }
}

// WHY: Controllers start while the server runs, after the catalog has moved
// into the workspace routes, so each start reads its old robot ID through this.
#[derive(Clone)]
pub(super) struct Adoption(Catalog);

impl Adoption {
    pub(super) fn existing_robot_id(&self, controller: &str) -> Result<Option<RobotId>> {
        self.0
            .existing_robot_id(controller)?
            .map(|id| RobotId::try_from(id).map_err(anyhow::Error::msg))
            .transpose()
    }
}

#[derive(Clone)]
struct Workspaces {
    directory: Directory,
    tokens: Arc<dyn AccountTokenStore>,
    catalog: Catalog,
    event_sessions: Arc<session_limits::SessionLimits>,
    connection_sessions: Arc<session_limits::SessionLimits>,
    download_sessions: Arc<session_limits::SessionLimits>,
    job_sessions: Arc<session_limits::SessionLimits>,
    camera_journal: Option<Arc<hebbian_rua_server::web::SharedCameraJournal>>,
    camera_sessions: Arc<session_limits::SessionLimits>,
    viewers: Arc<viewers::Viewers>,
    download_links: recordings::DownloadLinks,
}

impl CatalogView {
    // INVARIANT: A robot belongs to a workspace only while every one of its control groups does.
    fn controller_workspace(&self, controller: &ControllerDescriptor) -> Option<&str> {
        let mut workspace = None;
        for role in &controller.control_group_ids {
            let mut matches = self.control_groups.iter().filter(|control_group| {
                control_group.controller_id == controller.id
                    && &control_group.server_control_group == role
            });
            let owner = matches.next()?.workspace_id.as_str();
            if matches.next().is_some() || workspace.is_some_and(|previous| previous != owner) {
                return None;
            }
            workspace = Some(owner);
        }
        workspace
    }

    fn robot(&self, robot_id: Uuid) -> Option<&RobotIdentity> {
        let robot_id = robot_id.to_string();
        self.robots.iter().find(|robot| robot.id == robot_id)
    }
}

impl Workspaces {
    async fn catalog(
        &self,
        actor: Actor,
        controllers: &[ControllerDescriptor],
    ) -> Result<CatalogView> {
        self.catalog.view(actor, controllers).await
    }
}

#[derive(Clone)]
struct WorkspaceDatabase {
    path: Option<PathBuf>,
    initialized: Arc<OnceCell<()>>,
}

// INVARIANT: Shared identity requires a signed-in account session for account and
// workspace administration; API tokens cannot use these routes.
fn account_routes(token_issuer: tokens::TokenIssuer) -> Router<Workspaces> {
    Router::new()
        .merge(tokens::api_routes(token_issuer))
        .route("/v1/workspaces", post(create))
        .route("/v1/workspaces/{workspace_id}/members", post(update_member))
        .route("/v1/workspaces/{workspace_id}/control-groups", post(assign))
        .layer(DefaultBodyLimit::max(4096))
}

fn robot_routes(
    provider: Option<WorkspaceIdentityProvider>,
    minimum: Option<semver::Version>,
) -> Router<Workspaces> {
    Router::new()
        .route("/v1/account", get(tokens::account_status))
        .route(
            "/v1/client-timings",
            post(crate::telemetry::client_timing).layer(DefaultBodyLimit::max(128)),
        )
        .route("/v1/workspaces", get(list))
        .route("/v1/workspaces/assignments", get(assignments))
        .route(
            "/v1/workspaces/{workspace_id}/control-groups",
            get(workspace_control_groups),
        )
        .merge(super::client_version::protect(
            robots::routes()
                .merge(recordings::routes(provider.clone()))
                .merge(live::routes(provider)),
            minimum,
        ))
}

fn database() -> WorkspaceDatabase {
    WorkspaceDatabase {
        path: database_path(),
        initialized: Arc::default(),
    }
}

fn state(
    directory: Directory,
    stores: WorkspaceStores,
    camera_journal: Option<Arc<hebbian_rua_server::web::SharedCameraJournal>>,
    limits: session_limits::ConcurrencyLimits,
) -> Workspaces {
    let limited = |limit| Arc::new(session_limits::SessionLimits::new(limit));
    Workspaces {
        directory,
        tokens: stores.tokens,
        catalog: stores.catalog,
        event_sessions: limited(limits.event_streams),
        connection_sessions: limited(limits.robot_connections),
        download_sessions: limited(limits.downloads),
        job_sessions: limited(limits.job_submissions),
        camera_journal,
        camera_sessions: limited(limits.camera_viewers),
        viewers: Arc::default(),
        download_links: recordings::DownloadLinks::new(),
    }
}

pub(super) fn routes(
    directory: Directory,
    access: Access,
    stores: WorkspaceStores,
    camera_journal: Option<Arc<hebbian_rua_server::web::SharedCameraJournal>>,
    minimum: Option<semver::Version>,
) -> Router {
    let limits = access.identity().map_or_else(
        Default::default,
        WorkspaceIdentityProvider::concurrency_limits,
    );
    let state = state(directory, stores, camera_journal, limits);
    match access {
        Access::LocalOperator { address } => account_routes(tokens::TokenIssuer::Instance)
            .merge(robot_routes(None, minimum))
            .merge(mcp::routes(&state, None))
            .merge(recordings::download_routes())
            .with_state(state)
            .layer(Extension(Actor::Local))
            .route_layer(middleware::from_fn_with_state(address, local_operator)),
        Access::SharedIdentity(provider) => routes::routes(*provider, state, minimum),
    }
}

pub(super) fn database_path() -> Option<PathBuf> {
    std::env::var_os("RUA_WORKSPACE_DATABASE")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
                })
                .map(|data| data.join("rua/workspaces.sqlite3"))
        })
}

async fn local_operator(
    State(address): State<SocketAddr>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let local_host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|host| host.parse::<Authority>().ok())
        .filter(|authority| {
            authority.port_u16().unwrap_or(80) == address.port()
                && (authority.host().eq_ignore_ascii_case("localhost")
                    || authority
                        .host()
                        .trim_matches(['[', ']'])
                        .parse::<IpAddr>()
                        .is_ok_and(|ip| ip.to_canonical().is_loopback()))
        });
    let Some(host) = local_host.filter(|_| peer.ip().to_canonical().is_loopback()) else {
        return participant_error(
            StatusCode::FORBIDDEN,
            "This server accepts only local loopback callers",
        );
    };
    if headers
        .get(header::ORIGIN)
        .is_some_and(|origin| origin.as_bytes() != format!("http://{host}").as_bytes())
        || headers
            .get("sec-fetch-site")
            .is_some_and(|value| value == "cross-site")
    {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Call this server from its own local address",
        );
    }
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn initialize_database(path: &FilePath) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut database = open_database(path)?;
    // CONSTRAINT: Local servers on one machine share this database. A deferred
    // transaction that reads the schema and then writes fails at once when
    // another server is migrating; an immediate one waits on the busy timeout.
    let transaction =
        database.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS workspaces (
            id TEXT PRIMARY KEY NOT NULL,
            name TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS arm_assignments (
            arm_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL REFERENCES workspaces(id)
        );
        CREATE TABLE IF NOT EXISTS workspace_memberships (
            workspace_id TEXT NOT NULL REFERENCES workspaces(id),
            issuer TEXT NOT NULL,
            subject TEXT NOT NULL,
            role TEXT NOT NULL CHECK (role IN ('admin', 'member')),
            PRIMARY KEY (workspace_id, issuer, subject)
        );
        CREATE TABLE IF NOT EXISTS workspace_robots (
            id TEXT PRIMARY KEY NOT NULL,
            controller_id TEXT NOT NULL UNIQUE
        );
        CREATE TABLE IF NOT EXISTS retired_robots (
            id TEXT PRIMARY KEY NOT NULL,
            controller_id TEXT NOT NULL,
            retired_unix_millis INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS robot_aliases (
            workspace_id TEXT NOT NULL REFERENCES workspaces(id),
            robot_id TEXT NOT NULL REFERENCES workspace_robots(id),
            issuer TEXT NOT NULL,
            subject TEXT NOT NULL,
            alias TEXT NOT NULL,
            PRIMARY KEY (workspace_id, robot_id, issuer, subject),
            UNIQUE (workspace_id, issuer, subject, alias)
        );
        CREATE TABLE IF NOT EXISTS account_api_tokens (
            id TEXT PRIMARY KEY NOT NULL,
            issuer TEXT NOT NULL,
            subject TEXT NOT NULL,
            label TEXT NOT NULL,
            digest BLOB NOT NULL UNIQUE,
            scope TEXT NOT NULL DEFAULT 'read' CHECK (scope IN ('read', 'control')),
            expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS account_api_tokens_owner
        ON account_api_tokens (issuer, subject, expires_at);",
    )?;
    transaction.execute(
        "INSERT OR IGNORE INTO workspaces (id, name) VALUES (?1, 'Default')",
        [DEFAULT_WORKSPACE.to_string()],
    )?;
    transaction.commit()?;
    Ok(())
}

fn open_database(path: &FilePath) -> Result<Connection> {
    let database = Connection::open(path)?;
    database.busy_timeout(Duration::from_secs(5))?;
    database.pragma_update(None, "foreign_keys", true)?;
    Ok(database)
}

async fn use_database(
    database: WorkspaceDatabase,
    operation: impl FnOnce(&Connection) -> Result<Response> + Send + 'static,
) -> Response {
    match run_database_operation(database, operation).await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "Workspace database operation failed");
            workspace_unavailable()
        }
    }
}

async fn run_database_operation<T: Send + 'static>(
    database: WorkspaceDatabase,
    operation: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    let path = database
        .path
        .context("Set RUA_WORKSPACE_DATABASE to a local database path")?;
    database
        .initialized
        .get_or_try_init(|| async {
            let path = path.clone();
            tokio::task::spawn_blocking(move || initialize_database(&path)).await?
        })
        .await?;
    tokio::task::spawn_blocking(move || operation(&open_database(&path)?)).await?
}

fn read_workspaces(database: &Connection) -> Result<Vec<WorkspaceSummary>> {
    let mut statement = database.prepare("SELECT id, name FROM workspaces ORDER BY name, id")?;
    let workspaces = statement
        .query_map([], |row| {
            Ok(WorkspaceSummary {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(workspaces)
}

fn account_memberships(
    database: &Connection,
    actor: &Actor,
) -> Result<BTreeMap<String, WorkspaceRole>> {
    let (issuer, subject) = match actor {
        Actor::Account {
            issuer,
            subject,
            operator: false,
            ..
        }
        | Actor::ApiToken {
            issuer, subject, ..
        }
        | Actor::ConnectedApp {
            issuer, subject, ..
        } => (issuer, subject),
        Actor::Local | Actor::Account { operator: true, .. } => return Ok(BTreeMap::new()),
    };
    let mut query = database.prepare(
        "SELECT workspace_id, role FROM workspace_memberships WHERE issuer = ?1 AND subject = ?2",
    )?;
    Ok(query
        .query_map(params![issuer, subject], |row| {
            let role = if row.get::<_, String>(1)? == "admin" {
                WorkspaceRole::Admin
            } else {
                WorkspaceRole::Member
            };
            Ok((row.get(0)?, role))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

async fn update_member(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(workspace): Path<Uuid>,
    Json(input): Json<UpdateWorkspaceMemberRequest>,
) -> Response {
    change_member(state, actor, workspace, input).await
}

async fn change_member(
    state: Workspaces,
    actor: Actor,
    workspace: Uuid,
    input: UpdateWorkspaceMemberRequest,
) -> Response {
    let Actor::Account { issuer, .. } = &actor else {
        return participant_error(StatusCode::FORBIDDEN, "Sign in to manage workspace members");
    };
    if input.subject.trim().is_empty() || input.subject.len() > 255 {
        return participant_error(
            StatusCode::BAD_REQUEST,
            "Enter a valid identity provider subject",
        );
    }
    let issuer = issuer.clone();
    state
        .catalog
        .change_member(actor, issuer, workspace, input)
        .await
}

fn visible_workspaces(database: &Connection, actor: &Actor) -> Result<Vec<WorkspaceMembership>> {
    let memberships = account_memberships(database, actor)?;
    Ok(read_workspaces(database)?
        .into_iter()
        .filter_map(|workspace| {
            let role = if actor.is_operator() {
                WorkspaceRole::Admin
            } else {
                *memberships.get(&workspace.id)?
            };
            Some(WorkspaceMembership { role, workspace })
        })
        .collect())
}

#[tracing::instrument(
    name = "GET /v1/workspaces",
    target = "rua::workspaces",
    skip_all,
    fields(http_response_status_code = tracing::field::Empty)
)]
async fn list(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    let response = match state.catalog(actor, &[]).await {
        Ok(view) => Json(WorkspaceMemberships {
            workspaces: view.workspaces,
        })
        .into_response(),
        Err(error) => catalog_failure(&error),
    };
    tracing::Span::current().record("http_response_status_code", response.status().as_u16());
    response
}

async fn assignments(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
) -> Response {
    let controllers = state.directory.workspace_topology();
    let view = match state.catalog(actor, &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let visible: HashSet<_> = view
        .workspaces
        .iter()
        .map(|membership| membership.workspace.id.as_str())
        .collect();
    let control_groups = view.assigned_control_groups(|workspace| visible.contains(workspace));
    Json(WorkspaceAssignments {
        workspaces: view.workspaces,
        control_groups,
    })
    .into_response()
}

async fn create(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Json(input): Json<CreateWorkspaceRequest>,
) -> Response {
    create_workspace(state, actor, input).await
}

async fn create_workspace(
    state: Workspaces,
    actor: Actor,
    input: CreateWorkspaceRequest,
) -> Response {
    if matches!(actor, Actor::ConnectedApp { .. }) || !state.catalog.can_create(&actor) {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Your account cannot create a workspace",
        );
    }
    let name = input.name.trim().to_owned();
    if !(1..=80).contains(&name.chars().count()) {
        return participant_error(
            StatusCode::BAD_REQUEST,
            "Enter a workspace name of 1 to 80 characters",
        );
    }
    state.catalog.create_workspace(actor, name).await
}

fn read_assignments(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<Vec<CatalogControlGroup>> {
    let mut statement = database.prepare("SELECT arm_id, workspace_id FROM arm_assignments")?;
    let assignments = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let default = DEFAULT_WORKSPACE.to_string();
    Ok(controllers
        .iter()
        .flat_map(|controller| {
            controller
                .control_group_ids
                .iter()
                .map(|control_group_id| CatalogControlGroup {
                    id: control_group_id.clone(),
                    name: control_group_id.clone(),
                    controller_id: controller.id.clone(),
                    workspace_id: assignments
                        .get(control_group_id)
                        .unwrap_or(&default)
                        .clone(),
                    server_control_group: control_group_id.clone(),
                })
        })
        .collect())
}

fn catalog_failure(error: &anyhow::Error) -> Response {
    tracing::error!(%error, "Workspace catalog read failed");
    workspace_unavailable()
}

async fn workspace_control_groups(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(workspace_id): Path<Uuid>,
) -> Response {
    let controllers = state.directory.workspace_topology();
    let view = match state.catalog(actor, &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let workspace_id = workspace_id.to_string();
    if !view
        .workspaces
        .iter()
        .any(|membership| membership.workspace.id == workspace_id)
    {
        return participant_error(StatusCode::NOT_FOUND, "Workspace unavailable");
    }
    let control_groups = view.assigned_control_groups(|workspace| workspace == workspace_id);
    Json(WorkspaceControlGroups { control_groups }).into_response()
}

impl CatalogView {
    fn assigned_control_groups(
        &self,
        include_workspace: impl Fn(&str) -> bool,
    ) -> Vec<WorkspaceControlGroup> {
        let robot_ids: BTreeMap<_, _> = self
            .robots
            .iter()
            .map(|robot| {
                (
                    (robot.workspace_id.as_str(), robot.controller_id.as_str()),
                    &robot.id,
                )
            })
            .collect();
        self.control_groups
            .iter()
            .filter(|control_group| include_workspace(&control_group.workspace_id))
            .map(|control_group| WorkspaceControlGroup {
                id: control_group.id.clone(),
                name: control_group.name.clone(),
                workspace_id: control_group.workspace_id.clone(),
                robot_id: robot_ids
                    .get(&(
                        control_group.workspace_id.as_str(),
                        control_group.controller_id.as_str(),
                    ))
                    .copied()
                    .cloned(),
            })
            .collect()
    }
}

async fn assign(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(workspace): Path<Uuid>,
    Json(input): Json<AssignWorkspaceControlGroupRequest>,
) -> Response {
    let controllers = state.directory.workspace_topology();
    state
        .catalog
        .assign_control_group(actor, workspace, input, &controllers)
        .await
}
