mod dashboard;
mod discovery;
mod identity;
mod live;
mod postgres;
mod tokens;

use identity::Actor;
pub(super) use identity::{Provider as WorkspaceIdentityProvider, routes as authenticated_routes};
use postgres::PostgresCatalog;

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State};
use axum::http::{StatusCode, header, uri::Authority};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use hebbian_contracts::{
    AssignWorkspaceArmRequest, AssignWorkspaceArmResponse, ControllerDescriptor,
    CreateWorkspaceRequest, CreateWorkspaceResponse, WorkspaceArmAssignment,
    WorkspaceArmAssignments, WorkspaceMembership, WorkspaceMemberships, WorkspaceRole,
    WorkspaceSummary,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use super::{Directory, maintenance, participant_error};

pub(super) fn hosted_catalog(
    runtime: &tokio::runtime::Handle,
    identity: Option<&WorkspaceIdentityProvider>,
) -> Result<Option<PostgresCatalog>> {
    let postgres = PostgresCatalog::configured(runtime)?;
    anyhow::ensure!(
        postgres.is_none() || identity.is_some_and(WorkspaceIdentityProvider::uses_supabase),
        "The hosted workspace catalog requires the Supabase identity verifier"
    );
    Ok(postgres)
}

const DEFAULT_WORKSPACE: Uuid = Uuid::from_u128(0xfaef_996c_61c5_41f2_a47c_a075_54dd_05b0);

#[derive(Clone)]
struct Workspaces {
    directory: Directory,
    database: WorkspaceDatabase,
    postgres: Option<PostgresCatalog>,
    camera_sessions: Arc<CameraSessions>,
}

struct CameraSessions {
    total: Arc<Semaphore>,
    accounts: Mutex<HashMap<(String, String), Weak<Semaphore>>>,
}

#[derive(Default)]
struct CatalogView {
    workspaces: Vec<WorkspaceMembership>,
    arms: Vec<WorkspaceArmAssignment>,
    unassigned: Vec<WorkspaceArmAssignment>,
}

impl Workspaces {
    fn can_create(&self, actor: &Actor) -> bool {
        match &self.postgres {
            Some(_) => matches!(actor, Actor::Account { .. }),
            None => actor.is_operator(),
        }
    }

    async fn catalog(
        &self,
        actor: Actor,
        controllers: &[ControllerDescriptor],
    ) -> Result<CatalogView> {
        if let Some(postgres) = &self.postgres {
            return postgres.view(&actor, controllers).await;
        }
        let controllers = controllers.to_vec();
        run_database_operation(self.database.clone(), move |database| {
            let transaction = database.unchecked_transaction()?;
            let workspaces = visible_workspaces(&transaction, &actor)?;
            let mut arms = read_assignments(&transaction, &controllers)?;
            arms.retain(|arm| {
                workspaces
                    .iter()
                    .any(|membership| membership.workspace.id == arm.workspace_id)
            });
            transaction.commit()?;
            Ok(CatalogView {
                workspaces,
                arms,
                unassigned: Vec::new(),
            })
        })
        .await
    }

    fn reserve_camera_viewer(&self, actor: &Actor) -> Option<[OwnedSemaphorePermit; 2]> {
        let (issuer, subject) = match actor {
            Actor::Account {
                issuer, subject, ..
            }
            | Actor::ApiToken {
                issuer, subject, ..
            } => (issuer, subject),
            Actor::Local => return None,
        };
        let total = self
            .camera_sessions
            .total
            .clone()
            .try_acquire_owned()
            .ok()?;
        let mut accounts = self.camera_sessions.accounts.lock().ok()?;
        accounts.retain(|_, capacity| capacity.strong_count() != 0);
        let capacity = accounts
            .entry((issuer.clone(), subject.clone()))
            .or_default();
        let account = capacity.upgrade().unwrap_or_else(|| {
            let semaphore = Arc::new(Semaphore::new(8));
            *capacity = Arc::downgrade(&semaphore);
            semaphore
        });
        Some([total, account.try_acquire_owned().ok()?])
    }
}

#[derive(Clone)]
struct WorkspaceDatabase {
    path: Option<PathBuf>,
    initialized: Arc<OnceCell<()>>,
}

fn api_routes() -> Router<Workspaces> {
    Router::new()
        .route("/v1/workspaces", get(list).post(create))
        .route("/v1/workspaces/{workspace_id}/arms", post(assign))
}

fn inventory_routes() -> Router<Workspaces> {
    Router::new().route("/v1/arm-assignments", get(assignments))
}

fn state(directory: Directory) -> Workspaces {
    Workspaces {
        directory,
        postgres: None,
        camera_sessions: Arc::new(CameraSessions {
            total: Arc::new(Semaphore::new(64)),
            accounts: Mutex::default(),
        }),
        database: WorkspaceDatabase {
            path: database_path(),
            initialized: Arc::default(),
        },
    }
}

pub(super) fn routes(directory: Directory, address: SocketAddr) -> Router {
    api_routes()
        .merge(inventory_routes())
        .merge(dashboard::routes())
        .with_state(state(directory))
        .layer(DefaultBodyLimit::max(4096))
        .layer(Extension(Actor::Local))
        .route_layer(middleware::from_fn_with_state(address, local_operator))
}

fn database_path() -> Option<PathBuf> {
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
        return participant_error(StatusCode::FORBIDDEN, "Open Workspaces over local loopback");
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
            "Open Workspaces from its local address",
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
    let transaction = database.transaction()?;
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
    let has_token_scope = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('account_api_tokens') WHERE name = 'scope')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_token_scope {
        transaction.execute(
            "ALTER TABLE account_api_tokens ADD COLUMN scope TEXT NOT NULL DEFAULT 'read'
                CHECK (scope IN ('read', 'control'))",
            [],
        )?;
    }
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

fn workspace_unavailable() -> Response {
    participant_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Workspace service is unavailable",
    )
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
        }
        | Actor::ApiToken {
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

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateMember {
    subject: String,
    role: MembershipChange,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum MembershipChange {
    Admin,
    Member,
    Remove,
}

async fn update_member(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(workspace): Path<Uuid>,
    Json(input): Json<UpdateMember>,
) -> Response {
    change_member(state, actor, workspace, input).await
}

async fn change_member(
    state: Workspaces,
    actor: Actor,
    workspace: Uuid,
    input: UpdateMember,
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
    if let Some(postgres) = &state.postgres {
        let (Some(caller), Ok(subject)) = (
            postgres::account_subject(&actor),
            Uuid::parse_str(&input.subject),
        ) else {
            return participant_error(StatusCode::BAD_REQUEST, "Enter a valid Supabase account ID");
        };
        return match postgres
            .change_member(caller, actor.is_operator(), workspace, subject, input.role)
            .await
        {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => postgres::refused_write(&error),
        };
    }
    let issuer = issuer.clone();
    let workspace = workspace.to_string();
    use_database(state.database, move |database| {
        let transaction = Transaction::new_unchecked(database, TransactionBehavior::Immediate)?;
        if !actor.is_operator() && !matches!(account_memberships(&transaction, &actor)?.get(&workspace), Some(WorkspaceRole::Admin)) {
            return Ok(participant_error(StatusCode::FORBIDDEN, "Workspace administrator permission required"));
        }
        match input.role {
            MembershipChange::Admin | MembershipChange::Member => {
                let role = if matches!(input.role, MembershipChange::Admin) { "admin" } else { "member" };
                let changed = transaction.execute(
                    "INSERT INTO workspace_memberships (workspace_id, issuer, subject, role)
                     SELECT id, ?2, ?3, ?4 FROM workspaces WHERE id = ?1
                     ON CONFLICT (workspace_id, issuer, subject) DO UPDATE SET role = excluded.role",
                    params![workspace, issuer, input.subject, role],
                )?;
                if changed == 0 {
                    return Ok(participant_error(StatusCode::NOT_FOUND, "Workspace unavailable"));
                }
            }
            MembershipChange::Remove => {
                transaction.execute(
                    "DELETE FROM workspace_memberships WHERE workspace_id = ?1 AND issuer = ?2 AND subject = ?3",
                    params![workspace, issuer, input.subject],
                )?;
            }
        }
        transaction.commit()?;
        Ok(StatusCode::NO_CONTENT.into_response())
    }).await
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

async fn list(State(state): State<Workspaces>, Extension(actor): Extension<Actor>) -> Response {
    match state.catalog(actor, &[]).await {
        Ok(view) => Json(WorkspaceMemberships {
            workspaces: view.workspaces,
        })
        .into_response(),
        Err(error) => catalog_failure(&error),
    }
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
    if !state.can_create(&actor) {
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
    if let Some(postgres) = &state.postgres {
        let Some(caller) = postgres::account_subject(&actor) else {
            return participant_error(StatusCode::FORBIDDEN, "Sign in to create a workspace");
        };
        return match postgres.create(caller, &name).await {
            Ok(workspace_id) => (
                StatusCode::CREATED,
                Json(CreateWorkspaceResponse { workspace_id }),
            )
                .into_response(),
            Err(error) => postgres::refused_write(&error),
        };
    }
    use_database(state.database, move |database| {
        let workspace = Uuid::new_v4();
        database.execute(
            "INSERT INTO workspaces (id, name) VALUES (?1, ?2)",
            params![workspace.to_string(), name],
        )?;
        Ok((
            StatusCode::CREATED,
            Json(CreateWorkspaceResponse {
                workspace_id: workspace.to_string(),
            }),
        )
            .into_response())
    })
    .await
}

fn read_assignments(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<Vec<WorkspaceArmAssignment>> {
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
                .arm_ids
                .iter()
                .map(|arm_id| WorkspaceArmAssignment {
                    id: arm_id.clone(),
                    name: arm_id.clone(),
                    controller_id: Some(controller.id.clone()),
                    workspace_id: assignments.get(arm_id).unwrap_or(&default).clone(),
                })
        })
        .collect())
}

fn catalog_failure(error: &anyhow::Error) -> Response {
    tracing::error!(%error, "Workspace catalog read failed");
    workspace_unavailable()
}

async fn assignments(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
) -> Response {
    let Some((controllers, _)) = state.directory.workspace_topology() else {
        return maintenance();
    };
    match state.catalog(actor, &controllers).await {
        Ok(view) => Json(WorkspaceArmAssignments { arms: view.arms }).into_response(),
        Err(error) => catalog_failure(&error),
    }
}

async fn assign(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(workspace): Path<Uuid>,
    Json(input): Json<AssignWorkspaceArmRequest>,
) -> Response {
    if !actor.is_operator() {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Instance operator permission required",
        );
    }
    assign_arm(state, actor, workspace, input).await
}

async fn assign_arm(
    state: Workspaces,
    actor: Actor,
    workspace: Uuid,
    input: AssignWorkspaceArmRequest,
) -> Response {
    let Some((controllers, _)) = state.directory.workspace_topology() else {
        return maintenance();
    };
    if !controllers
        .iter()
        .any(|controller| controller.arm_ids.contains(&input.arm_id))
    {
        return participant_error(StatusCode::NOT_FOUND, "Arm unavailable");
    }
    if let Some(postgres) = &state.postgres {
        let Some(caller) = postgres::account_subject(&actor) else {
            return participant_error(StatusCode::FORBIDDEN, "Sign in to assign an arm");
        };
        return match postgres.assign(caller, workspace, &input.arm_id).await {
            Ok(()) => Json(AssignWorkspaceArmResponse { assigned: true }).into_response(),
            Err(error) => postgres::refused_write(&error),
        };
    }
    use_database(state.database, move |database| {
        let workspace_id = workspace.to_string();
        if database
            .query_row(
                "SELECT id FROM workspaces WHERE id = ?1",
                [&workspace_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .is_none()
        {
            return Ok(participant_error(
                StatusCode::NOT_FOUND,
                "Workspace unavailable",
            ));
        }
        database.execute(
            "INSERT INTO arm_assignments (arm_id, workspace_id) VALUES (?1, ?2)
             ON CONFLICT (arm_id) DO UPDATE SET workspace_id = excluded.workspace_id",
            params![input.arm_id, workspace_id],
        )?;
        Ok(Json(AssignWorkspaceArmResponse { assigned: true }).into_response())
    })
    .await
}
