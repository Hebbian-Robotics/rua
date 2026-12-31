use hebbian_contracts::RobotId;
mod access;
mod catalog;
mod enrollment;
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
    AccountTokenStore, Actor, CatalogControlGroup, CatalogView, CatalogWrite, CatalogWriteError,
    RobotIdentity, WorkspaceCatalog, WorkspaceCatalogFactory, workspace_unavailable,
};
use identity::Provider as WorkspaceIdentityProvider;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use crate::database::{Connection, Database as WorkspaceDatabase, params};
use anyhow::Result;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State};
use axum::http::{StatusCode, header, uri::Authority};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use hebbian_contracts::{
    AssignWorkspaceControlGroupRequest, AssignWorkspaceControlGroupResponse, ControllerDescriptor,
    CreateWorkspaceRequest, CreateWorkspaceResponse, MembershipChange,
    UpdateWorkspaceMemberRequest, WorkspaceAssignments, WorkspaceControlGroup,
    WorkspaceControlGroups, WorkspaceMembership, WorkspaceMemberships, WorkspaceRole,
    WorkspaceSummary,
};
use uuid::Uuid;

use super::{Directory, participant_error};

#[derive(Clone)]
pub(super) enum OperatorAccess {
    Loopback {
        port: u16,
    },
    Network(SocketAddr),
    Published {
        authority: Authority,
        origin: String,
    },
}

impl OperatorAccess {
    fn network(address: SocketAddr) -> Result<Self> {
        let Some(value) = std::env::var_os("RUA_UNAUTHENTICATED_ORIGIN") else {
            return Ok(Self::Network(address));
        };
        let url = reqwest::Url::parse(value.to_str().unwrap_or_default())?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "RUA_UNAUTHENTICATED_ORIGIN must be an HTTP or HTTPS origin"
        );
        let origin = url.origin().ascii_serialization();
        let authority = origin
            .parse::<axum::http::Uri>()?
            .authority()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Missing public API host"))?;
        Ok(Self::Published { authority, origin })
    }

    // INVARIANT: A browser can send matching Host and Origin for a DNS name
    // controlled by another site. Check the host even for requests without Origin.
    fn trusted_origin(&self, host: &Authority, peer: SocketAddr) -> Option<String> {
        let ip = host
            .host()
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .ok()
            .map(|ip| ip.to_canonical());
        let port = host.port_u16().unwrap_or(80);
        match self {
            Self::Loopback { port: bound } => {
                let local = host.host().eq_ignore_ascii_case("localhost")
                    || ip.is_some_and(|ip| ip.is_loopback());
                (local && port == *bound && peer.ip().to_canonical().is_loopback())
                    .then(|| format!("http://{host}"))
            }
            Self::Network(bound) => {
                let matches = ip.is_some_and(|ip| {
                    bound.ip().is_unspecified() || ip == bound.ip().to_canonical()
                }) || (host.host().eq_ignore_ascii_case("localhost")
                    && peer.ip().to_canonical().is_loopback());
                (matches && port == bound.port()).then(|| format!("http://{host}"))
            }
            Self::Published { authority, origin } => (authority == host).then(|| origin.clone()),
        }
    }
}

pub(super) enum Access {
    Operator(OperatorAccess),
    SharedIdentity(Box<WorkspaceIdentityProvider>),
}

impl Access {
    pub(super) fn from_environment(
        address: SocketAddr,
        factory: Option<crate::workspace_catalog::WorkspaceIdentityFactory>,
        allow_unauthenticated: bool,
    ) -> Result<Self> {
        if let Some(path) = std::env::var_os("RUA_WORKSPACE_OIDC_CONFIG") {
            anyhow::ensure!(
                !allow_unauthenticated,
                "--allow-unauthenticated cannot be combined with RUA_WORKSPACE_OIDC_CONFIG"
            );
            anyhow::ensure!(
                address.ip().to_canonical().is_loopback(),
                "Bind the shared workspace server to loopback behind an HTTPS reverse proxy"
            );
            let provider = WorkspaceIdentityProvider::load(std::path::Path::new(&path), factory)?;
            return Ok(Self::SharedIdentity(Box::new(provider)));
        }
        if allow_unauthenticated {
            eprintln!(
                "WARNING: Unauthenticated network access enabled on {address}. Anyone who can reach this API can control every robot, read recordings and change workspace assignments. Restrict access to trusted clients."
            );
            return Ok(Self::Operator(OperatorAccess::network(address)?));
        }
        anyhow::ensure!(
            address.ip().to_canonical().is_loopback(),
            "Bind --http-address to loopback or explicitly grant all reachable clients operator access with --allow-unauthenticated"
        );
        Ok(Self::Operator(OperatorAccess::Loopback {
            port: address.port(),
        }))
    }

    fn identity(&self) -> Option<&WorkspaceIdentityProvider> {
        match self {
            Self::Operator(_) => None,
            Self::SharedIdentity(provider) => Some(provider),
        }
    }
}

pub(super) fn configured_catalog(
    runtime: &tokio::runtime::Handle,
    access: &Access,
    factory: Option<WorkspaceCatalogFactory>,
    database: Option<WorkspaceDatabase>,
) -> Result<WorkspaceStores> {
    let (catalog, builtin_database): (Arc<dyn WorkspaceCatalog>, _) = if let Some(factory) = factory
    {
        let identity = access.identity().map(WorkspaceIdentityProvider::kind);
        (factory(identity)?, None)
    } else {
        // INVARIANT: A server without a catalog extension must never activate a different authorization store.
        match std::env::var("RUA_WORKSPACE_CATALOG").as_deref() {
            Ok("built-in") | Err(std::env::VarError::NotPresent) => {}
            _ => anyhow::bail!("This server launcher only supports the built-in workspace catalog"),
        }
        let database = match database {
            Some(database) => database,
            None => WorkspaceDatabase::configured()?,
        };
        (Arc::new(database.clone()), Some(database))
    };
    let tokens = catalog.account_tokens();
    if builtin_database.is_none()
        && let Some(path) = crate::database::sqlite_path().filter(|path| path.exists())
    {
        let source = WorkspaceDatabase::sqlite(&path)?;
        runtime.block_on(tokens::move_local_tokens(source, tokens.as_ref()))?;
    }
    Ok(WorkspaceStores {
        catalog,
        tokens,
        builtin_database,
    })
}

const DEFAULT_WORKSPACE: Uuid = Uuid::from_u128(0xfaef_996c_61c5_41f2_a47c_a075_54dd_05b0);

pub(super) struct WorkspaceStores {
    pub(super) catalog: Arc<dyn WorkspaceCatalog>,
    tokens: Arc<dyn AccountTokenStore>,
    pub(super) builtin_database: Option<WorkspaceDatabase>,
}

// WHY: A controller's first persistent record adopts the ID minted by the
// built-in catalog, so aliases and bookmarks survive.
#[derive(Clone)]
pub(super) struct Adoption(pub(super) Option<WorkspaceDatabase>);

impl Adoption {
    pub(super) fn existing_robot_id(&self, controller: &str) -> Result<Option<RobotId>> {
        let Some(database) = &self.0 else {
            return Ok(None);
        };
        database.read(|connection| {
            connection.query_optional(
                "SELECT id FROM workspace_robots WHERE controller_id = $1",
                params![controller],
                |row| RobotId::try_from(row.get::<String>(0)?).map_err(anyhow::Error::msg),
            )
        })
    }
}

#[derive(Clone)]
struct Workspaces {
    directory: Directory,
    tokens: Arc<dyn AccountTokenStore>,
    catalog: Arc<dyn WorkspaceCatalog>,
    builtin_database: Option<WorkspaceDatabase>,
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

// INVARIANT: Shared identity requires a signed-in account session for account and
// workspace administration; API tokens cannot use these routes.
fn account_routes(
    token_issuer: tokens::TokenIssuer,
    enrollment: Option<Arc<crate::run::enrollment::EnrollmentPool>>,
) -> Router<Workspaces> {
    let mut routes = Router::new();
    if let Some(store) = enrollment {
        routes = routes.route(
            "/v1/robot-enrollments",
            post(enrollment::enroll)
                .layer::<_, std::convert::Infallible>(DefaultBodyLimit::max(32 * 1024))
                .layer(Extension(store)),
        );
    }
    routes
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
        builtin_database: stores.builtin_database,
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
    enrollment: Option<Arc<crate::run::enrollment::EnrollmentPool>>,
) -> Router {
    let limits = access.identity().map_or_else(
        Default::default,
        WorkspaceIdentityProvider::concurrency_limits,
    );
    let state = state(directory, stores, camera_journal, limits);
    match access {
        Access::Operator(access) => account_routes(tokens::TokenIssuer::Instance, enrollment)
            .merge(robot_routes(None, minimum))
            .merge(mcp::routes(&state, None))
            .merge(recordings::download_routes())
            .with_state(state)
            .layer(Extension(Actor::Local))
            .route_layer(middleware::from_fn_with_state(access, operator_access)),
        Access::SharedIdentity(provider) => routes::routes(*provider, state, minimum, enrollment),
    }
}

async fn operator_access(
    State(access): State<OperatorAccess>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|host| host.parse::<Authority>().ok())
        .filter(|host| !host.as_str().contains('@'))
    else {
        return participant_error(StatusCode::BAD_REQUEST, "A valid Host header is required");
    };
    let Some(expected_origin) = access.trusted_origin(&host, peer) else {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Use the server address or its configured origin",
        );
    };
    if headers
        .get_all(header::ORIGIN)
        .iter()
        .any(|origin| origin.as_bytes() != expected_origin.as_bytes())
        || headers
            .get_all("sec-fetch-site")
            .iter()
            .any(|value| value == "cross-site")
    {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Call this server from its own origin",
        );
    }
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn unix_seconds() -> Result<i64> {
    Ok(i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
    )?)
}

async fn read_database<T: Send + 'static>(
    database: WorkspaceDatabase,
    operation: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || database.read(operation)).await?
}

async fn write_catalog<T: Send + 'static>(
    database: WorkspaceDatabase,
    operation: impl FnOnce(&Connection) -> Result<CatalogWrite<T>> + Send + 'static,
) -> CatalogWrite<T> {
    run_database_operation(database, operation)
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Workspace database operation failed");
            Err(CatalogWriteError::Unavailable)
        })
}

async fn run_database_operation<T: Send + 'static>(
    database: WorkspaceDatabase,
    operation: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || database.write(operation)).await?
}

fn read_workspaces(database: &Connection) -> Result<Vec<WorkspaceSummary>> {
    database.query_all(
        "SELECT id, name FROM workspaces ORDER BY name, id",
        params![],
        |row| {
            Ok(WorkspaceSummary {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        },
    )
}

fn account_memberships(
    database: &Connection,
    actor: &Actor,
) -> Result<BTreeMap<String, WorkspaceRole>> {
    let Some((issuer, subject)) = actor.principal().filter(|_| !actor.is_operator()) else {
        return Ok(BTreeMap::new());
    };
    let memberships = database.query_all(
        "SELECT workspace_id, role FROM workspace_memberships WHERE issuer = $1 AND subject = $2",
        params![issuer, subject],
        |row| {
            let role = if row.get::<String>(1)? == "admin" {
                WorkspaceRole::Admin
            } else {
                WorkspaceRole::Member
            };
            Ok((row.get(0)?, role))
        },
    )?;
    Ok(memberships.into_iter().collect())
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
    let Actor::Account { .. } = &actor else {
        return participant_error(StatusCode::FORBIDDEN, "Sign in to manage workspace members");
    };
    if input.subject.trim().is_empty() || input.subject.len() > 255 {
        return participant_error(
            StatusCode::BAD_REQUEST,
            "Enter a valid identity provider subject",
        );
    }
    state
        .catalog
        .change_member_as(&actor, workspace, input)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .into_response()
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
    let response = match state.catalog.view(&actor, &[]).await {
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
    let view = match state.catalog.view(&actor, &controllers).await {
        Ok(view) => view,
        Err(error) => return catalog_failure(&error),
    };
    let control_groups = view.assigned_control_groups(|_| true);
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
    state
        .catalog
        .create_workspace_as(&actor, &name)
        .await
        .map(|workspace| {
            (
                StatusCode::CREATED,
                Json(CreateWorkspaceResponse {
                    workspace_id: workspace.to_string(),
                }),
            )
        })
        .into_response()
}

fn read_assignments(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<Vec<CatalogControlGroup>> {
    let assignments: BTreeMap<String, String> = database
        .query_all(
            "SELECT arm_id, workspace_id FROM arm_assignments",
            params![],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .into_iter()
        .collect();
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
    let view = match state.catalog.view(&actor, &controllers).await {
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

fn assignment_forbidden() -> CatalogWriteError {
    CatalogWriteError::Forbidden(
        "An instance operator or signed-in inventory organizer must assign the control group",
    )
}

async fn assign(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(workspace): Path<Uuid>,
    Json(input): Json<AssignWorkspaceControlGroupRequest>,
) -> Response {
    // INVARIANT: Only a signed-in account may ask an external inventory
    // service to authorize an assignment in the same transaction as the write.
    let may_assign = match actor {
        Actor::Account { .. } => true,
        Actor::Local => state.builtin_database.is_some(),
        Actor::ApiToken { .. } | Actor::ConnectedApp { .. } => false,
    };
    if !may_assign {
        return assignment_forbidden().into_response();
    }
    let controllers = state.directory.workspace_topology();
    state
        .catalog
        .assign_control_group_as(&actor, workspace, input, &controllers)
        .await
        .map(|()| Json(AssignWorkspaceControlGroupResponse { assigned: true }))
        .into_response()
}
