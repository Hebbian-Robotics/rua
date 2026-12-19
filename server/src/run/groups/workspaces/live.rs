use crate::workspace_catalog::RobotLookup;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use axum::{Extension, Router};
use hebbian_rua_core::runtime::{ClientAccount, SessionAuthorization};
use hebbian_rua_schema::HttpMethod;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tower::ServiceExt;

use super::identity::{Provider, request_bearer};
use super::robots::robot_unavailable;
use super::session_limits::SessionLimits;
use super::{Actor, Workspaces, catalog_failure, participant_error};
use crate::run::groups::Group;
use crate::run::groups::sessions::SessionCaller;

const AUTHORIZATION_INTERVAL: Duration = Duration::from_secs(2);
const AUTHORIZATION_DEADLINE: Duration = Duration::from_secs(10);

// INVARIANT: Robot operations are served under `/v1/robots/{robot_id}` only after
// the caller's workspace grants the robot.
pub(super) fn routes(provider: Option<Provider>) -> Router<Workspaces> {
    let mut routes = Router::new();
    for operation in hebbian_rua_schema::robot_operations() {
        let handler = match operation.method {
            HttpMethod::Get => get(robot_request),
            HttpMethod::Post => post(robot_request),
            HttpMethod::Put => put(robot_request),
            HttpMethod::Delete => delete(robot_request),
        };
        routes = routes.route(operation.path, handler);
    }
    Router::new()
        .nest("/v1/robots/{robot_id}", routes)
        .layer(Extension(Revalidation(provider)))
}

// WHY: Re-checks a long-lived shared session. A local operator has no credential to revoke.
#[derive(Clone)]
struct Revalidation(Option<Provider>);

// CONSTRAINT: The controller runtime serves its status and reconnect routes by controller name.
fn runtime_path(path: &str, controller_id: &str) -> Option<String> {
    match path {
        "/controller" => Some(format!("/controllers/{controller_id}")),
        "/controller/reconnect" => Some(format!("/controllers/{controller_id}/reconnect")),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RobotRequestKind {
    EventStream,
    LiveConnection,
    Download,
    JobSubmission,
    CameraPublishing,
    CameraPreview,
    ReadOnlyQuery,
    Ordinary,
}

enum SessionKind {
    Connection,
    Download,
    Events,
    Job,
    Camera,
}

impl RobotRequestKind {
    fn classify(path: &str, method: &Method) -> Self {
        let get = method == Method::GET;
        match path {
            "/events" | "/history/changes" if get => Self::EventStream,
            _ if get && path.starts_with("/session/connections/") => Self::LiveConnection,
            _ if get && (path.starts_with("/recordings/") || path.starts_with("/traces/")) => {
                Self::Download
            }
            "/job-runs" if method == Method::POST => Self::JobSubmission,
            "/media/camera-invites" | "/media/camera-publish-token" => Self::CameraPublishing,
            "/media/access-token" => Self::CameraPreview,
            "/observations" | "/history/search" | "/session/search" => Self::ReadOnlyQuery,
            _ => Self::Ordinary,
        }
    }

    const fn streaming(self) -> bool {
        matches!(
            self,
            Self::EventStream | Self::LiveConnection | Self::Download
        )
    }

    fn permit(self, method: &Method, actor: &Actor) -> Result<(), Response> {
        if (self == Self::CameraPublishing || method == Method::DELETE)
            && !matches!(actor, Actor::Account { .. } | Actor::Local)
        {
            return Err(participant_error(
                StatusCode::FORBIDDEN,
                "Sign in to manage recordings or publish cameras",
            ));
        }
        if !method.is_safe() && self != Self::ReadOnlyQuery && !actor.can_control() {
            return Err(participant_error(
                StatusCode::FORBIDDEN,
                "Robot control permission required",
            ));
        }
        Ok(())
    }

    const fn session(self) -> Option<SessionKind> {
        match self {
            Self::Download => Some(SessionKind::Download),
            Self::EventStream => Some(SessionKind::Events),
            Self::LiveConnection => Some(SessionKind::Connection),
            Self::JobSubmission => Some(SessionKind::Job),
            Self::CameraPreview => Some(SessionKind::Camera),
            Self::CameraPublishing | Self::ReadOnlyQuery | Self::Ordinary => None,
        }
    }
}

impl SessionKind {
    const fn limits(self, state: &Workspaces) -> &Arc<SessionLimits> {
        match self {
            Self::Connection => &state.connection_sessions,
            Self::Download => &state.download_sessions,
            Self::Events => &state.event_sessions,
            Self::Job => &state.job_sessions,
            Self::Camera => &state.camera_sessions,
        }
    }
}

fn session_caller(state: &Workspaces, actor: &Actor, workspace_id: String) -> SessionCaller {
    let account = match actor {
        Actor::Local => None,
        Actor::ApiToken {
            issuer, subject, ..
        }
        | Actor::Account {
            issuer, subject, ..
        }
        | Actor::ConnectedApp {
            issuer, subject, ..
        } => Some(ClientAccount {
            issuer: issuer.clone(),
            subject: subject.clone(),
        }),
    };
    SessionCaller {
        workspace_id,
        account,
        catalog: state.catalog.clone(),
    }
}

#[derive(serde::Deserialize)]
struct ViewerQuery {
    viewer_id: Option<uuid::Uuid>,
}

fn reserve_viewer(
    state: &Workspaces,
    actor: &Actor,
    robot: uuid::Uuid,
    request: &Request,
) -> Result<Option<Arc<std::sync::atomic::AtomicBool>>, Response> {
    let Actor::Account {
        issuer, subject, ..
    } = actor
    else {
        return Ok(None);
    };
    let query = axum::extract::Query::<ViewerQuery>::try_from_uri(request.uri())
        .map_err(|_| participant_error(StatusCode::BAD_REQUEST, "Invalid camera viewer ID"))?;
    let Some(page) = query.viewer_id else {
        return Ok(None);
    };
    state
        .viewers
        .reserve(super::viewers::ViewerKey {
            issuer: issuer.clone(),
            subject: subject.clone(),
            robot,
            page,
        })
        .map(Some)
        .ok_or_else(|| {
            participant_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Previous camera viewer is closing. Retry shortly.",
            )
        })
}

async fn robot_request(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Extension(Revalidation(provider)): Extension<Revalidation>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(parameters): Path<std::collections::HashMap<String, String>>,
    mut request: Request,
) -> Response {
    let Some(robot_id) = parameters
        .get("robot_id")
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
    else {
        return robot_unavailable();
    };
    let (group, workspace) = match authorized_robot(&state, &actor, robot_id).await {
        Ok(group) => group,
        Err(response) => return response,
    };
    let path = request.uri().path().to_owned();
    let kind = RobotRequestKind::classify(&path, request.method());
    if let Err(refusal) = kind.permit(request.method(), &actor) {
        return refusal;
    }
    if let Some(runtime_path) = runtime_path(&path, &group.provisioned.id) {
        let Ok(uri) = runtime_path.parse() else {
            return robot_unavailable();
        };
        *request.uri_mut() = uri;
    }
    let streaming = kind.streaming();
    let submission = kind == RobotRequestKind::JobSubmission;
    let publishing = kind == RobotRequestKind::CameraPublishing;
    let camera = kind == RobotRequestKind::CameraPreview;
    let superseded = if camera && provider.is_some() {
        match reserve_viewer(&state, &actor, robot_id, &request) {
            Ok(lease) => lease,
            Err(response) => return response,
        }
    } else {
        None
    };
    let limits = kind.session().map(|session| session.limits(&state));
    let caller = session_caller(&state, &actor, workspace.clone());
    // INVARIANT: Shared sessions hold any configured capacity and are revoked with their
    // credential. A local operator's sessions need neither.
    let access = match (limits, provider) {
        (Some(limits), Some(provider)) if !matches!(actor, Actor::Local) => {
            let Some(permits) = limits.reserve(&actor) else {
                return participant_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Active workspace session limit reached",
                );
            };
            Some(SharedControllerAccess {
                state,
                provider,
                headers: request.headers().clone(),
                robot_id,
                workspace,
                permits: permits.into(),
            })
        }
        _ => None,
    };
    super::super::reset_request_scope(&mut request, peer);
    request.extensions_mut().insert(caller);
    if submission && let Some(access) = access.clone() {
        request
            .extensions_mut()
            .insert(SessionAuthorization::new(move || {
                let access = access.clone();
                async move { access.still_authorized(true).await }
            }));
    }
    if camera && let Some(access) = access.clone() {
        let Some(journal) = access.state.camera_journal.clone() else {
            return participant_error(
                StatusCode::CONFLICT,
                "Shared camera previews use HTTP snapshots on this instance",
            );
        };
        let capacity = Arc::clone(&access.permits);
        let authorization = SessionAuthorization::new(move || {
            let access = access.clone();
            let closing = superseded
                .as_ref()
                .is_some_and(|previous| previous.load(std::sync::atomic::Ordering::Acquire));
            async move { !closing && access.still_authorized(false).await }
        });
        request
            .extensions_mut()
            .insert(hebbian_rua_server::web::SharedCameraSession::new(
                authorization,
                capacity,
                journal,
            ));
    }
    if publishing {
        request
            .extensions_mut()
            .insert(hebbian_rua_server::web::AuthorizedCameraPublisher);
    }
    let Ok(response) = group.routes().oneshot(request).await;
    let Some(access) = access.filter(|_| streaming && response.status().is_success()) else {
        return response;
    };
    guard_stream(response, access)
}

pub(super) async fn authorized_robot(
    state: &Workspaces,
    actor: &Actor,
    robot_id: uuid::Uuid,
) -> Result<(Arc<Group>, String), Response> {
    let controllers = state.directory.workspace_topology();
    let route = state
        .catalog
        .robot_route(actor, &controllers, robot_id)
        .await
        .map_err(|error| catalog_failure(&error))?;
    let robot = match route {
        RobotLookup::Found(robot) => robot,
        RobotLookup::Missing(view) => {
            return Err(
                super::robots::retired_robot(state, &controllers, robot_id, async {
                    match view {
                        Some(view) => Ok(view),
                        None => state.catalog(actor.clone(), &controllers).await,
                    }
                })
                .await,
            );
        }
    };
    let group = state
        .directory
        .group(&robot.controller_id)
        .ok_or_else(robot_unavailable)?;
    Ok((group, robot.workspace_id))
}

#[derive(Clone)]
struct SharedControllerAccess {
    state: Workspaces,
    provider: Provider,
    headers: HeaderMap,
    robot_id: uuid::Uuid,
    workspace: String,
    permits: Arc<[tokio::sync::OwnedSemaphorePermit]>,
}

enum Authorization {
    Authorized,
    Denied,
    Unavailable,
}

impl SharedControllerAccess {
    async fn still_authorized(&self, control: bool) -> bool {
        matches!(
            tokio::time::timeout(AUTHORIZATION_DEADLINE, async {
                loop {
                    match self.check_authorization(control).await {
                        Authorization::Authorized => return true,
                        Authorization::Denied => return false,
                        // WHY: A temporary failure is distinct from revocation within the check deadline.
                        Authorization::Unavailable => {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                }
            })
            .await,
            Ok(true)
        )
    }

    async fn check_authorization(&self, control: bool) -> Authorization {
        let Some(token) = request_bearer(&self.headers) else {
            return Authorization::Denied;
        };
        let actor = match self
            .provider
            .revalidate_api_credential(token, &self.state)
            .await
        {
            Ok(Some(actor)) if !control || actor.can_control() => actor,
            Ok(_) => return Authorization::Denied,
            Err(_) => return Authorization::Unavailable,
        };
        let controllers = self.state.directory.workspace_topology();
        let Ok(route) = self
            .state
            .catalog
            .robot_route(&actor, &controllers, self.robot_id)
            .await
        else {
            return Authorization::Unavailable;
        };
        match route {
            RobotLookup::Found(robot)
                if robot.workspace_id == self.workspace
                    && self.state.directory.group(&robot.controller_id).is_some() =>
            {
                Authorization::Authorized
            }
            RobotLookup::Found(_) | RobotLookup::Missing(_) => Authorization::Denied,
        }
    }
}

fn guard_stream(response: Response, access: SharedControllerAccess) -> Response {
    // WHY: Ranged archive reads retain their original length and content range.
    let (parts, body) = response.into_parts();
    let mut body = body.into_data_stream();
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let mut next_check = tokio::time::Instant::now()
            + hebbian_rua_server::workspace_catalog::first_recheck_delay();
        loop {
            tokio::select! {
                biased;
                () = sender.closed() => break,
                () = tokio::time::sleep_until(next_check) => {
                    if !access.still_authorized(false).await {
                        break;
                    }
                    next_check = tokio::time::Instant::now() + AUTHORIZATION_INTERVAL;
                }
                permit = sender.reserve() => {
                    let Ok(permit) = permit else { break; };
                    tokio::select! {
                        biased;
                        () = sender.closed() => break,
                        () = tokio::time::sleep_until(next_check) => {}
                        item = body.next() => match item {
                            Some(item) => { permit.send(item); }
                            None => break,
                        },
                    }
                }
            }
        }
    });
    Response::from_parts(parts, Body::from_stream(ReceiverStream::new(receiver)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connected_apps_use_robots_but_cannot_delete_recordings_or_publish_cameras() {
        let app = Actor::ConnectedApp {
            issuer: "https://identity.example".into(),
            subject: "ada".into(),
            app: crate::workspace_catalog::ConnectedApp {
                client_id: "app".into(),
                name: "Claude".into(),
            },
            expires_at: u64::MAX,
        };
        let permitted = |method: Method, path: &str| {
            RobotRequestKind::classify(path, &method)
                .permit(&method, &app)
                .is_ok()
        };
        assert!(permitted(Method::POST, "/job-runs"));
        assert!(!permitted(Method::DELETE, "/recordings/one"));
        assert!(!permitted(Method::POST, "/media/camera-publish-token"));
    }
}
