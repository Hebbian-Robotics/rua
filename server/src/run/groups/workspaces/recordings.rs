use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use hebbian_contracts::{
    RecordingDownloadLink, RobotSession, SessionId, SessionPhase, SessionQuery, SessionRecording,
    SessionRecordings, UnixNanos,
};
use hebbian_rua_core::runtime::{JobHistory, JobRuntime};
use recordings::{ArchiveStatus, RecordingLibrary};
use serde::Deserialize;
use tokio_stream::StreamExt as _;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::access::authorized_robot;
use super::identity::{Provider, request_bearer};
use super::{Actor, Workspaces, participant_error};
use crate::run::groups::{Group, reset_request_scope};

const LINK_LIFETIME: Duration = Duration::from_mins(5);
const MAXIMUM_OPEN_LINKS: u64 = 10_000;

pub(super) fn routes(provider: Option<Provider>) -> Router<Workspaces> {
    Router::new()
        .route("/v1/robots/{robot_id}/session-recordings", get(list))
        .route(
            "/v1/robots/{robot_id}/session-recordings/{session_id}/download-link",
            get(create_link),
        )
        .layer(Extension(IdentityProvider(provider)))
}

// SAFETY: A browser sends no credential when it follows a download link, so the
// unguessable code in the path is the only proof of access. Serve nothing else here.
pub(super) fn download_routes() -> Router<Workspaces> {
    Router::new().route("/v1/recording-downloads/{code}", get(download))
}

// INVARIANT: A link names one recording for one caller and workspace. Links are
// kept only in memory, so restarting the server invalidates them.
#[derive(Clone)]
pub(super) struct DownloadLinks(moka::future::Cache<Uuid, DownloadGrant>);

#[derive(Clone)]
struct IdentityProvider(Option<Provider>);

#[derive(Clone)]
enum Requester {
    LocalOperator,
    Remote {
        provider: Box<Provider>,
        token: String,
    },
}

impl Requester {
    // INVARIANT: Revoking the credential that requested a link also revokes the link.
    // Repeated downloads share the identity lookup limits of signed-in requests.
    async fn current_actor(
        &self,
        state: &Workspaces,
        peer: SocketAddr,
        headers: &HeaderMap,
    ) -> Result<Actor, Response> {
        let Self::Remote { provider, token } = self else {
            return Ok(Actor::Local);
        };
        match provider
            .identify_api_credential(peer, headers, token, Some(state))
            .await
        {
            Ok(Some(actor)) => Ok(actor),
            Ok(None) => Err(link_expired()),
            Err(refusal) if refusal.status() == StatusCode::UNAUTHORIZED => Err(link_expired()),
            Err(refusal) => Err(refusal),
        }
    }
}

#[derive(Clone)]
struct DownloadGrant {
    requester: Requester,
    robot_id: Uuid,
    workspace_id: String,
    recording: String,
}

impl DownloadLinks {
    pub(super) fn new() -> Self {
        Self(
            moka::future::Cache::builder()
                .time_to_live(LINK_LIFETIME)
                .max_capacity(MAXIMUM_OPEN_LINKS)
                .build(),
        )
    }
}

fn unavailable() -> Response {
    participant_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Recordings are temporarily unavailable",
    )
}

fn link_expired() -> Response {
    participant_error(
        StatusCode::NOT_FOUND,
        "This download link has expired. Request a new one",
    )
}

fn recording_not_found() -> Response {
    participant_error(StatusCode::NOT_FOUND, "Recording unavailable")
}

async fn recording_sources(group: &Group) -> Result<(Arc<JobRuntime>, RecordingLibrary), Response> {
    let current = group.current.read().await;
    let installed = current.as_ref().ok_or_else(unavailable)?;
    Ok((
        Arc::clone(&installed.job_runtime),
        installed.mounted.recording_library.clone(),
    ))
}

// INVARIANT: A recording can be downloaded only after its session ends.
fn finished_recording(session: &RobotSession) -> Option<(&str, UnixNanos)> {
    match (&session.recording, &session.phase) {
        (
            Some(recording),
            SessionPhase::Ended {
                ended_unix_nano, ..
            },
        ) => Some((recording, *ended_unix_nano)),
        (None, _) | (Some(_), SessionPhase::Active | SessionPhase::Ending { .. }) => None,
    }
}

fn list_finished(
    sessions: &[RobotSession],
    stored: &[hebbian_contracts::Recording],
) -> Vec<SessionRecording> {
    sessions
        .iter()
        .filter_map(|session| {
            let (name, ended_unix_nano) = finished_recording(session)?;
            let recording = stored
                .iter()
                .find(|recording| recording.name == name && recording.mcap_path.is_some())?;
            Some(SessionRecording {
                session_id: session.id.clone(),
                started_unix_nano: session.started_unix_nano,
                ended_unix_nano,
                size_bytes: recording.size_bytes,
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct ListQuery {
    before_unix_nano: Option<UnixNanos>,
}

async fn list(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Path(robot_id): Path<Uuid>,
    Query(query): Query<ListQuery>,
) -> Result<Json<SessionRecordings>, Response> {
    let (group, workspace_id) = authorized_robot(&state, &actor, robot_id).await?;
    let (runtime, library) = recording_sources(&group).await?;
    let search = SessionQuery {
        until_unix_nano: query.before_unix_nano,
        ..SessionQuery::default()
    };
    let matches = search_sessions(runtime.history(), search, workspace_id).await?;
    let (stored, archive) = library.with_archived().await.map_err(|error| {
        tracing::error!(%error, "Cannot list recordings");
        unavailable()
    })?;
    Ok(Json(SessionRecordings {
        recordings: list_finished(&matches.sessions, &stored.recordings),
        archive_unavailable: archive == ArchiveStatus::Unavailable,
        older_before_unix_nano: matches
            .sessions
            .last()
            .filter(|_| matches.truncated)
            .map(|session| session.started_unix_nano),
    }))
}

// INVARIANT: A controller can move between workspaces. Only the workspace that
// ran a session may see its recording.
async fn search_sessions(
    history: Option<&JobHistory>,
    query: SessionQuery,
    workspace_id: String,
) -> Result<hebbian_contracts::SessionMatches, Response> {
    history
        .ok_or_else(unavailable)?
        .search_sessions(query, Some(workspace_id))
        .await
        .map_err(|error| {
            tracing::error!(%error, "Cannot search recorded sessions");
            unavailable()
        })
}

async fn create_link(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Extension(IdentityProvider(provider)): Extension<IdentityProvider>,
    Path((robot_id, session_id)): Path<(Uuid, SessionId)>,
    headers: HeaderMap,
) -> Result<Json<RecordingDownloadLink>, Response> {
    let (group, workspace_id) = authorized_robot(&state, &actor, robot_id).await?;
    let (runtime, library) = recording_sources(&group).await?;
    let search = SessionQuery {
        session_id: Some(session_id),
        ..SessionQuery::default()
    };
    let matches = search_sessions(runtime.history(), search, workspace_id.clone()).await?;
    let recording = matches
        .sessions
        .first()
        .and_then(finished_recording)
        .map(|(recording, _)| recording.to_owned())
        .ok_or_else(recording_not_found)?;
    let stored = library.contains(&recording).await.map_err(|error| {
        tracing::error!(%error, "Cannot find a recording");
        unavailable()
    })?;
    if !stored {
        return Err(recording_not_found());
    }
    let requester = match provider {
        None => Requester::LocalOperator,
        Some(provider) => Requester::Remote {
            provider: Box::new(provider),
            token: request_bearer(&headers)
                .ok_or_else(recording_not_found)?
                .to_owned(),
        },
    };
    let code = Uuid::new_v4();
    let expires_unix_nano = UnixNanos(
        UnixNanos::now()
            .0
            .saturating_add(LINK_LIFETIME.as_secs() * 1_000_000_000),
    );
    let grant = DownloadGrant {
        requester,
        robot_id,
        workspace_id,
        recording,
    };
    state.download_links.0.insert(code, grant).await;
    Ok(Json(RecordingDownloadLink {
        path: format!("/v1/recording-downloads/{}", code.simple()),
        expires_unix_nano,
    }))
}

#[derive(Deserialize)]
struct DownloadQuery {
    filename: Option<String>,
}

// SAFETY: The name goes into a response header, so only plain characters are allowed.
fn attachment(filename: &str) -> Option<HeaderValue> {
    let plain = filename
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if !plain || filename.starts_with('.') || filename.len() > 150 {
        return None;
    }
    let name = filename
        .strip_suffix(".mcap")
        .filter(|name| !name.is_empty())?;
    HeaderValue::from_str(&format!("attachment; filename=\"{name}.mcap\"")).ok()
}

async fn download(
    State(state): State<Workspaces>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(code): Path<String>,
    Query(query): Query<DownloadQuery>,
    mut request: Request,
) -> Result<Response, Response> {
    let code = Uuid::parse_str(&code).map_err(|_| link_expired())?;
    let grant = state
        .download_links
        .0
        .get(&code)
        .await
        .ok_or_else(link_expired)?;
    let filename = query
        .filename
        .unwrap_or_else(|| format!("{}.mcap", grant.recording));
    let disposition = attachment(&filename).ok_or_else(|| {
        participant_error(
            StatusCode::BAD_REQUEST,
            "Use letters, digits, dots, dashes and underscores in a file name ending in .mcap",
        )
    })?;
    // INVARIANT: Losing access to the robot also revokes links created before that.
    let actor = grant
        .requester
        .current_actor(&state, peer, request.headers())
        .await?;
    let (group, workspace_id) = authorized_robot(&state, &actor, grant.robot_id).await?;
    if workspace_id != grant.workspace_id {
        return Err(recording_not_found());
    }
    let capacity = if matches!(actor, Actor::Local) {
        Vec::new()
    } else {
        state.download_sessions.reserve(&actor).ok_or_else(|| {
            participant_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many downloads are running. Try again when one finishes",
            )
        })?
    };
    *request.uri_mut() = format!("/recordings/{}/recording.mcap", grant.recording)
        .parse()
        .map_err(|_| recording_not_found())?;
    reset_request_scope(&mut request, peer);
    let Ok(mut response) = group.routes().oneshot(request).await;
    if !response.status().is_success() {
        return Ok(response);
    }
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    // INVARIANT: The download holds its capacity until the last byte is sent.
    let (parts, body) = response.into_parts();
    let body = body.into_data_stream().map(move |chunk| {
        let _held = &capacity;
        chunk
    });
    Ok(Response::from_parts(parts, Body::from_stream(body)).into_response())
}
