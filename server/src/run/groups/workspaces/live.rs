use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};
use hebbian_rua_core::runtime::SessionAuthorization;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tower::ServiceExt;

use super::identity::{Provider, request_bearer};
use super::{Actor, Workspaces, catalog_failure, participant_error};
use crate::run::groups::Group;

const AUTHORIZATION_INTERVAL: Duration = Duration::from_secs(2);
const AUTHORIZATION_DEADLINE: Duration = Duration::from_secs(10);

pub(super) fn routes(provider: Provider) -> Router<Workspaces> {
    // INVARIANT: Only participant operations belong here. Deployment, pairing and
    // configuration use a separately authenticated controller scope.
    let mut routes = Router::new();
    for path in [
        "/health",
        "/version",
        "/state",
        "/robot",
        "/instance",
        "/run",
        "/capabilities",
        "/events",
        "/model/{arm}/{*asset}",
        "/controllers",
        "/controllers/{group}",
        "/jobs/compiled/{id}",
        "/job-runs/{id}",
        "/job-runs/{id}/completion",
        "/job-runs/{id}/trace",
        "/job-runs/{id}/images",
        "/operations/{id}",
        "/cameras",
        "/cameras/{name}",
        "/media/access-token",
        "/media/shared-cameras",
        "/media/local-cameras",
        "/media/status",
        "/recording/enabled",
        "/recording/status",
        "/recordings",
        "/history/tasks/{id}/events/{after}",
        "/history/changes",
        "/traces",
        "/traces/{id}",
    ] {
        routes = routes.route(path, get(controller_request));
    }
    for path in [
        "/commands",
        "/pose_previews",
        "/jobs/compile",
        "/jobs/compiled/import",
        "/job-runs",
        "/job-runs/{id}/cancel",
        "/operations/{id}/completion",
        "/observations",
        "/controllers/{group}/reconnect",
        "/media/phone-invites",
        "/media/camera-publish-token",
        "/recording/start",
        "/recording/ensure",
        "/recording/stop",
        "/history/events",
        "/history/search",
        "/run/events",
        "/run/spans",
    ] {
        routes = routes.route(path, post(controller_request));
    }
    routes = routes.route(
        "/recordings/{*path}",
        get(controller_request).delete(controller_request),
    );
    Router::new()
        .nest("/v1/controllers/{controller}", routes)
        .layer(Extension(provider))
}

async fn controller_request(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Extension(provider): Extension<Provider>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(parameters): Path<std::collections::HashMap<String, String>>,
    mut request: Request,
) -> Response {
    let Some(controller) = parameters.get("controller") else {
        return controller_unavailable();
    };
    let (group, workspace) = match authorized_group(&state, &actor, controller).await {
        Ok(group) => group,
        Err(response) => return response,
    };
    let path = request.uri().path();
    let events = matches!(path, "/events" | "/history/changes");
    let download = path.starts_with("/recordings/") || path.starts_with("/traces/");
    let streaming = (events || download) && request.method() == Method::GET;
    let submission = path == "/job-runs" && request.method() == Method::POST;
    let publishing = matches!(path, "/media/phone-invites" | "/media/camera-publish-token");
    if (publishing || request.method() == Method::DELETE) && !matches!(actor, Actor::Account { .. })
    {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Sign in to manage recordings or publish cameras",
        );
    }
    if !request.method().is_safe()
        && !matches!(path, "/observations" | "/history/search")
        && !actor.can_control()
    {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Controller control permission required",
        );
    }
    let camera = path == "/media/access-token";
    let limits = if streaming && download {
        Some(&state.download_sessions)
    } else if streaming {
        Some(&state.event_sessions)
    } else if submission {
        Some(&state.job_sessions)
    } else {
        camera.then_some(&state.camera_sessions)
    };
    let access = if let Some(limits) = limits {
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
            controller: controller.clone(),
            workspace,
            permits: Arc::new(permits),
        })
    } else {
        None
    };
    // INVARIANT: The controller router must extract its own path captures.
    request.extensions_mut().clear();
    request.extensions_mut().insert(ConnectInfo(peer));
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
            async move { access.still_authorized(false).await }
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

fn controller_unavailable() -> Response {
    participant_error(StatusCode::NOT_FOUND, "Controller unavailable")
}

async fn authorized_group(
    state: &Workspaces,
    actor: &Actor,
    controller_id: &str,
) -> Result<(Arc<Group>, String), Response> {
    let Some((group, controller)) = state.directory.workspace_controller(controller_id)? else {
        return Err(controller_unavailable());
    };
    let view = state
        .catalog(actor.clone(), std::slice::from_ref(&controller))
        .await
        .map_err(|error| catalog_failure(&error))?;
    let workspace = view
        .controller_workspace(&controller)
        .ok_or_else(controller_unavailable)?;
    Ok((group, workspace.to_owned()))
}

#[derive(Clone)]
struct SharedControllerAccess {
    state: Workspaces,
    provider: Provider,
    headers: HeaderMap,
    controller: String,
    workspace: String,
    permits: Arc<[tokio::sync::OwnedSemaphorePermit; 2]>,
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
        match authorized_group(&self.state, &actor, &self.controller).await {
            Ok((_, workspace)) if workspace == self.workspace => Authorization::Authorized,
            Ok(_) => Authorization::Denied,
            Err(response) if response.status() == StatusCode::NOT_FOUND => Authorization::Denied,
            Err(_) => Authorization::Unavailable,
        }
    }
}

fn guard_stream(response: Response, access: SharedControllerAccess) -> Response {
    // WHY: Ranged archive reads retain their original length and content range.
    let (parts, body) = response.into_parts();
    let mut body = body.into_data_stream();
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let mut next_check = tokio::time::Instant::now() + AUTHORIZATION_INTERVAL;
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
