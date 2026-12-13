use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Router};
use hebbian_rua_core::runtime::SessionAuthorization;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tower::ServiceExt;

use super::identity::{Provider, request_bearer};
use super::{
    Actor, Workspaces, participant_error, run_database_operation, visible_arm_assignments,
    workspace_unavailable,
};
use crate::run::groups::Group;

const AUTHORIZATION_INTERVAL: Duration = Duration::from_secs(2);
const AUTHORIZATION_DEADLINE: Duration = Duration::from_secs(10);

pub(super) fn routes(provider: Provider) -> Router<Workspaces> {
    Router::new()
        .route(
            "/v1/controllers/{controller}/state",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/robot",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/instance",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/capabilities",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/events",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/model/{arm}/{*asset}",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/commands",
            post(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/pose_previews",
            post(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/jobs/compile",
            post(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/jobs/compiled/import",
            post(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/jobs/compiled/{id}",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/job-runs",
            post(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/job-runs/{id}",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/job-runs/{id}/cancel",
            post(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/job-runs/{id}/completion",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/operations/{id}",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/operations/{id}/completion",
            post(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/cameras",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/cameras/{name}",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/media/access-token",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/media/local-cameras",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/media/status",
            get(controller_request),
        )
        .route(
            "/v1/controllers/{controller}/observations",
            post(controller_request),
        )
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
    let group = match authorized_group(&state, &actor, controller).await {
        Ok(group) => group,
        Err(response) => return response,
    };
    let Some(relative_path) = request.uri().path_and_query().and_then(|path| {
        path.as_str()
            .strip_prefix("/v1/controllers/")?
            .split_once('/')
            .map(|(_, rest)| format!("/{rest}"))
    }) else {
        return controller_unavailable();
    };
    let Ok(uri) = relative_path.parse::<Uri>() else {
        return controller_unavailable();
    };
    let streaming = uri.path() == "/events" && request.method() == Method::GET;
    let submission = uri.path() == "/job-runs" && request.method() == Method::POST;
    if request.method() == Method::POST && uri.path() != "/observations" && !actor.can_control() {
        return participant_error(
            StatusCode::FORBIDDEN,
            "Controller control permission required",
        );
    }
    let camera = uri.path() == "/media/access-token";
    let limits = if streaming {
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
    *request.uri_mut() = uri;
    let Ok(response) = group.routes().oneshot(request).await;
    let Some(access) = access.filter(|_| streaming && response.status().is_success()) else {
        return response;
    };
    guard_event_stream(response, access)
}

fn controller_unavailable() -> Response {
    participant_error(StatusCode::NOT_FOUND, "Controller unavailable")
}

async fn authorized_group(
    state: &Workspaces,
    actor: &Actor,
    controller_id: &str,
) -> Result<Arc<Group>, Response> {
    let Some((group, controller)) = state.directory.workspace_controller(controller_id)? else {
        return Err(controller_unavailable());
    };
    let arms = controller.arm_ids.clone();
    let actor = actor.clone();
    let authorized = run_database_operation(state.database.clone(), move |database| {
        let visible: HashSet<_> = visible_arm_assignments(database, &actor, &[controller])?
            .into_iter()
            .map(|arm| arm.id)
            .collect();
        Ok(!arms.is_empty() && arms.iter().all(|arm| visible.contains(arm)))
    })
    .await;
    match authorized {
        Ok(true) => Ok(group),
        Ok(false) => Err(controller_unavailable()),
        Err(error) => {
            tracing::error!(%error, "Could not check shared controller access");
            Err(workspace_unavailable())
        }
    }
}

#[derive(Clone)]
struct SharedControllerAccess {
    state: Workspaces,
    provider: Provider,
    headers: HeaderMap,
    controller: String,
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
            .revalidate_api_credential(token, &self.state.database)
            .await
        {
            Ok(Some(actor)) if !control || actor.can_control() => actor,
            Ok(_) => return Authorization::Denied,
            Err(_) => return Authorization::Unavailable,
        };
        match authorized_group(&self.state, &actor, &self.controller).await {
            Ok(_) => Authorization::Authorized,
            Err(response) if response.status() == StatusCode::NOT_FOUND => Authorization::Denied,
            Err(_) => Authorization::Unavailable,
        }
    }
}

fn guard_event_stream(response: Response, access: SharedControllerAccess) -> Response {
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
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
