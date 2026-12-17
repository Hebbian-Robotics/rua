use std::convert::Infallible;
use std::sync::{Arc, PoisonError, Weak};
use std::time::Duration;

use anyhow::Context as _;
use axum::extract::{Path, State};
use axum::http::{Extensions, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hebbian_contracts::{
    ConnectRequest, ConnectionId, DisconnectRequest, EndSessionRequest, RobotSession,
    SessionConnection, SessionEndReason, SessionId, SessionMatches, SessionPhase, SessionQuery,
};
use hebbian_rua_core::runtime::{
    CONNECTION_REQUIRED, ClientAccount, ClientIdentity, JobRuntime, RobotSessions, SessionOrigin,
};
use hebbian_rua_server::recording::RecordingManager;
use hebbian_rua_server::web_types::{Refusal, refusal};
use hebbian_rua_server::workspace_catalog::RobotAccess;
use tokio_stream::wrappers::ReceiverStream;

use super::Group;
use super::workspaces::Catalog;

const CONTROLLER_POLL_INTERVAL: Duration = Duration::from_secs(1);
const CONTROLLER_OFFLINE_GRACE: Duration = Duration::from_secs(15);
// WHY: A computer that loses power or its network never closes its stream, and a
// proxy can hide that. Opening the next stream proves the client is still there.
const LIVE_STREAM_LIMIT: Duration = Duration::from_secs(60);
// INVARIANT: A crash loses at most this much of an open session.
const CONFIRMATION_INTERVAL: Duration = Duration::from_secs(60);
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const ACCESS_CHECK_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(super) struct SessionCaller {
    pub(super) workspace_id: String,
    pub(super) account: Option<ClientAccount>,
    pub(super) catalog: Catalog,
}

impl SessionCaller {
    async fn ensure_access(&self) -> Result<(), String> {
        match self.catalog.robot_access(&self.workspace_id).await {
            Ok(RobotAccess::Allowed) => Ok(()),
            Ok(RobotAccess::Refused(message)) => Err(message),
            Err(error) => {
                tracing::error!(%error, "Cannot check workspace access to robots");
                Err("The session did not start because workspace access cannot be checked".into())
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct SessionService {
    sessions: RobotSessions,
    job_runtime: Arc<JobRuntime>,
    recording: RecordingManager,
    recording_required: bool,
    group: Weak<Group>,
    // INVARIANT: Writes are serialized, so an older snapshot cannot overwrite the
    // end of a session. It names the last session whose end is stored.
    stored_end: Arc<tokio::sync::Mutex<Option<SessionId>>>,
    // INVARIANT: Whoever started a session decides which workspace's access it needs.
    started_by: Arc<std::sync::Mutex<Option<(SessionId, SessionCaller)>>>,
}

impl SessionService {
    pub(super) fn new(
        group: &Arc<Group>,
        job_runtime: &Arc<JobRuntime>,
        recording: &RecordingManager,
    ) -> Self {
        Self {
            sessions: group.sessions.clone(),
            job_runtime: Arc::clone(job_runtime),
            recording: recording.clone(),
            recording_required: group.capabilities.recording_required(),
            group: Arc::downgrade(group),
            stored_end: Arc::default(),
            started_by: Arc::default(),
        }
    }

    async fn connect(
        &self,
        request: ConnectRequest,
        caller: Option<SessionCaller>,
        origin: SessionOrigin,
    ) -> Result<SessionConnection, String> {
        if self.recording_required && !request.record {
            return Err(
                "This server requires recording. Remove --no-record or set record=true to connect."
                    .into(),
            );
        }
        let (workspace_id, account) = caller
            .clone()
            .map(|caller| (caller.workspace_id, caller.account))
            .unzip();
        let origin = SessionOrigin {
            workspace_id,
            ..origin
        };
        let identity = ClientIdentity {
            client: request.client,
            account: account.flatten(),
        };
        let connection = self
            .sessions
            .connect(identity, origin, || async {
                if let Some(caller) = &caller {
                    caller.ensure_access().await?;
                }
                self.job_runtime
                    .confirm_assignment_for_session()
                    .await
                    .map_err(str::to_owned)?;
                self.settle_earlier_sessions().await.map_err(|error| {
                    tracing::error!(%error, "Cannot store robot sessions");
                    "The session did not start because it cannot be saved".to_owned()
                })?;
                if !request.record {
                    return Ok(None);
                }
                self.recording.start_recording().await.map(Some).map_err(|detail| {
                    if self.recording_required {
                        format!("This server requires recording, but the recorder could not start: {detail}")
                    } else {
                        format!("Recording is unavailable: {detail}. To connect without recording, use --no-record or record=false")
                    }
                })
            })
            .await?;
        if connection.started {
            *self
                .started_by
                .lock()
                .unwrap_or_else(PoisonError::into_inner) =
                caller.map(|caller| (connection.session.id.clone(), caller));
        }
        Ok(connection)
    }

    // INVARIANT: Runs only while no session is open, so every session storage
    // still shows as open was left behind by an earlier server process.
    async fn settle_earlier_sessions(&self) -> anyhow::Result<()> {
        self.store().await?;
        match self.job_runtime.history() {
            Some(history) => history.close_interrupted_sessions().await,
            None => Ok(()),
        }
    }

    async fn store(&self) -> anyhow::Result<()> {
        let mut stored_end = self.stored_end.lock().await;
        let (Some(history), Some(record)) =
            (self.job_runtime.history(), self.sessions.latest_record())
        else {
            return Ok(());
        };
        if stored_end.as_ref() == Some(&record.id) {
            return Ok(());
        }
        let ended = matches!(record.phase, SessionPhase::Ended { .. }).then(|| record.id.clone());
        history
            .save_session(record)
            .await
            .context("Save the robot session")?;
        if ended.is_some() {
            *stored_end = ended;
        }
        Ok(())
    }

    pub(super) async fn store_sessions(self) {
        let mut changes = self.sessions.changes();
        while !self.job_runtime.is_shutting_down() {
            // WHY: A failed write is retried at the next change or confirmation.
            if let Err(error) = self.store().await {
                tracing::warn!(%error, "Cannot store the robot session");
            }
            tokio::select! {
                robot_exists = changes.changed() => if !robot_exists { return },
                () = tokio::time::sleep(CONFIRMATION_INTERVAL) => {}
            }
        }
    }

    pub(super) async fn watch_workspace_access(self) {
        while !self.job_runtime.is_shutting_down() {
            tokio::time::sleep(ACCESS_CHECK_INTERVAL).await;
            let started_by = self
                .started_by
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let Some((session, caller)) =
                started_by.filter(|(id, _)| self.sessions.open_session_id().as_ref() == Some(id))
            else {
                continue;
            };
            match caller.catalog.robot_access(&caller.workspace_id).await {
                Ok(RobotAccess::Allowed) => {}
                Ok(RobotAccess::Refused(message)) => {
                    self.sessions.end_without_access(&session, message);
                }
                // WHY: A brief outage must not interrupt people who are operating a robot.
                Err(error) => tracing::warn!(%error, "Cannot check workspace access to robots"),
            }
        }
    }

    // INVARIANT: Running work counts as use, so a long job never ends its own session.
    pub(super) async fn end_idle_sessions(self) {
        while !self.job_runtime.is_shutting_down() {
            tokio::time::sleep(IDLE_CHECK_INTERVAL).await;
            if self.job_runtime.has_unfinished_work().await {
                self.sessions.record_use();
            } else {
                self.sessions.end_if_idle();
            }
        }
    }

    pub(super) fn routes(self) -> Router {
        Router::new()
            .route("/session", get(latest_session))
            .route("/session/connect", post(connect))
            .route(
                "/session/connections/{connection_id}/live",
                get(stay_connected),
            )
            .route("/session/disconnect", post(disconnect))
            .route("/session/end", post(end_session))
            .route("/session/search", post(search_sessions))
            .with_state(self)
    }

    pub(super) async fn close_ended_sessions(self) {
        while let Some(session) = self.sessions.wait_for_ending().await {
            self.job_runtime.wait_for_accepted_work().await;
            if self.job_runtime.is_shutting_down() {
                // INVARIANT: Retiring the installation closes the session.
                return;
            }
            if let Some(name) = &session.recording
                && let Err(error) = self.recording.finish_recording(name).await
            {
                tracing::warn!(session = %session.id, %error, "Session recording was not finalized");
            }
            self.sessions.finish_end(&session.id);
            // WHY: Camera changes saved during the session were waiting for it to end.
            if let Some(group) = self.group.upgrade() {
                let _ = tokio::task::spawn_blocking(move || group.apply_deferred_cameras()).await;
            }
        }
    }

    pub(super) fn end_reassigned(&self) {
        self.sessions
            .end_for_everyone(None, SessionEndReason::ControllerReassigned);
    }

    pub(super) async fn close_retired_session(&self) {
        self.end_reassigned();
        if let Some(session) = self.sessions.latest_record() {
            self.sessions.finish_end(&session.id);
        }
        if let Err(error) = self.store().await {
            tracing::warn!(%error, "Cannot store the end of the robot session");
        }
    }

    pub(super) async fn watch_controller(self, online: impl Fn() -> bool + Send + 'static) {
        let mut offline_since = None;
        while !self.job_runtime.is_shutting_down() {
            tokio::time::sleep(CONTROLLER_POLL_INTERVAL).await;
            if online() {
                offline_since = None;
                continue;
            }
            let since = *offline_since.get_or_insert_with(tokio::time::Instant::now);
            if since.elapsed() >= CONTROLLER_OFFLINE_GRACE {
                self.sessions
                    .end_for_everyone(None, SessionEndReason::ControllerOffline);
            }
        }
    }
}

// INVARIANT: A controller can move between workspaces. Its earlier sessions stay
// with the workspace that ran them.
fn caller_workspace(extensions: &Extensions) -> Option<&str> {
    extensions
        .get::<SessionCaller>()
        .map(|caller| caller.workspace_id.as_str())
}

async fn latest_session(
    State(service): State<SessionService>,
    extensions: Extensions,
) -> Json<Option<RobotSession>> {
    let workspace = caller_workspace(&extensions);
    Json(
        service.sessions.latest().filter(|session| {
            workspace.is_none_or(|id| session.workspace_id.as_deref() == Some(id))
        }),
    )
}

async fn connect(
    State(service): State<SessionService>,
    extensions: Extensions,
    Json(request): Json<ConnectRequest>,
) -> Result<Json<SessionConnection>, Refusal> {
    let origin = service
        .group
        .upgrade()
        .ok_or_else(|| {
            refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                super::ASSIGNMENT_UNAVAILABLE,
            )
        })?
        .session_origin()
        .await;
    let caller = extensions.get().cloned();
    // INVARIANT: A client that gives up while recording starts must not leave a
    // recording without a session. The session then ends as any dropped client's.
    tokio::spawn(async move { service.connect(request, caller, origin).await })
        .await
        .unwrap_or_else(|_| Err("The session did not start".into()))
        .map(Json)
        .map_err(|detail| refusal(StatusCode::CONFLICT, detail))
}

async fn stay_connected(
    State(service): State<SessionService>,
    Path(connection_id): Path<ConnectionId>,
) -> Response {
    let Some(mut live) = service.sessions.hold(&connection_id) else {
        return refusal(StatusCode::GONE, CONNECTION_REQUIRED).into_response();
    };
    let (events, receiver) = tokio::sync::mpsc::channel(1);
    // INVARIANT: This task owns the guard, so the client stays connected for
    // exactly as long as its response is open.
    tokio::spawn(async move {
        let limit = tokio::time::sleep(LIVE_STREAM_LIMIT);
        tokio::pin!(limit);
        loop {
            let session = tokio::select! {
                () = events.closed() => return,
                () = &mut limit => return,
                session = live.next_session() => session,
            };
            let Some(session) = session else { return };
            let Ok(event) = Event::default().event("session").json_data(session) else {
                return;
            };
            if events.send(Ok::<_, Infallible>(event)).await.is_err() {
                return;
            }
        }
    });
    Sse::new(ReceiverStream::new(receiver))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn disconnect(
    State(service): State<SessionService>,
    Json(request): Json<DisconnectRequest>,
) -> Json<Option<RobotSession>> {
    service.sessions.disconnect(&request.connection_id);
    Json(service.sessions.latest())
}

async fn end_session(
    State(service): State<SessionService>,
    Json(request): Json<EndSessionRequest>,
) -> Json<Option<RobotSession>> {
    service
        .sessions
        .end_for_everyone(Some(&request.session_id), SessionEndReason::Requested);
    Json(service.sessions.latest())
}

async fn search_sessions(
    State(service): State<SessionService>,
    extensions: Extensions,
    Json(query): Json<SessionQuery>,
) -> Result<Json<SessionMatches>, Refusal> {
    let unavailable = || {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Session history is unavailable",
        )
    };
    let history = service.job_runtime.history().ok_or_else(unavailable)?;
    history
        .search_sessions(query, caller_workspace(&extensions).map(str::to_owned))
        .await
        .map(Json)
        .map_err(|error| {
            tracing::error!(%error, "Cannot search robot sessions");
            unavailable()
        })
}

#[cfg(test)]
mod access_tests;
