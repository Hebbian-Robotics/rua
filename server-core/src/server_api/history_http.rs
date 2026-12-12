use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, OnceLock};

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hebbian_contracts::{
    AgentHistoryEvent, AgentHistoryEventReceipt, AgentHistoryPayload, HistoryQuery,
};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use super::job_history::{AgentEventReceipt, JobHistory};

#[derive(Clone, Copy)]
pub enum AgentTaskActivity {
    Started { record: bool },
    Progress,
    Finished,
}

pub(super) type AgentTaskObserver =
    Arc<dyn Fn(&str, AgentTaskActivity) -> Option<String> + Send + Sync>;

const RECENT_RECORDING_WARNING_LIMIT: usize = 256;
type RecordingWarnings = VecDeque<(String, String)>;

struct RecordingEvent {
    event: AgentHistoryEvent,
    reply: oneshot::Sender<Response>,
}

#[derive(Clone)]
struct HistoryHttpState {
    job_history: Arc<OnceLock<JobHistory>>,
    instance_id: String,
    task_observer: Arc<OnceLock<AgentTaskObserver>>,
    recording_events: Arc<OnceLock<mpsc::Sender<RecordingEvent>>>,
    retired: CancellationToken,
}

pub(super) fn routes<OuterState>(
    job_history: Arc<OnceLock<JobHistory>>,
    instance_id: String,
    task_observer: Arc<OnceLock<AgentTaskObserver>>,
    retired: CancellationToken,
) -> Router<OuterState>
where
    OuterState: Clone + Send + Sync + 'static,
{
    Router::new()
        .route(
            "/history/events",
            post(record_agent_event).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/history/tasks/{id}/events/{after}", get(read_task_events))
        .route("/history/search", post(search_history))
        .route("/history/changes", get(stream_history_changes))
        .with_state(HistoryHttpState {
            job_history,
            instance_id,
            task_observer,
            recording_events: Arc::default(),
            retired,
        })
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

async fn stream_history_changes(State(server): State<HistoryHttpState>) -> Response {
    let Some(history) = server.job_history.get() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut changes = history.subscribe();
    let (sender, receiver) = mpsc::channel(1);
    tokio::spawn(server.retired.run_until_cancelled_owned(async move {
        loop {
            // WHY: The first notice refreshes any history cached before this connection.
            let event = Event::default().event("history-changed").data("{}");
            if sender.send(Ok::<_, Infallible>(event)).await.is_err() {
                break;
            }
            tokio::select! {
                () = sender.closed() => break,
                update = changes.changed() => {
                    if update.is_err() {
                        break;
                    }
                }
            }
        }
    }));
    Sse::new(ReceiverStream::new(receiver))
        .keep_alive(KeepAlive::default())
        .into_response()
}

const SEARCH_TEXT_LIMIT_BYTES: usize = 512;

async fn search_history(
    State(server): State<HistoryHttpState>,
    Json(query): Json<HistoryQuery>,
) -> Response {
    if query
        .task_id
        .as_deref()
        .is_some_and(|id| !valid_identifier(id))
    {
        return (StatusCode::BAD_REQUEST, "Invalid task identifier").into_response();
    }
    if query
        .text
        .as_ref()
        .is_some_and(|text| text.len() > SEARCH_TEXT_LIMIT_BYTES)
    {
        return (
            StatusCode::BAD_REQUEST,
            "History search text is longer than 512 bytes (UTF-8)",
        )
            .into_response();
    }
    let Some(history) = server.job_history.get() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match history.search(query, server.instance_id.clone()).await {
        Ok(matches) => Json(matches).into_response(),
        Err(error) => {
            tracing::error!(%error, "Cannot search history");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

async fn record_agent_event(
    State(server): State<HistoryHttpState>,
    Json(event): Json<AgentHistoryEvent>,
) -> Response {
    if !valid_identifier(&event.event_id) || !valid_identifier(&event.task_id) {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid history event or task identifier",
        )
            .into_response();
    }
    let Some(history) = server.job_history.get() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    // INVARIANT: A finish must follow any pending recording start, including
    // authorization and receipt publication, even if the HTTP caller leaves.
    if matches!(
        event.event,
        AgentHistoryPayload::TaskStarted { record: true, .. }
            | AgentHistoryPayload::TaskFinished { .. }
    ) {
        let events = server
            .recording_events
            .get_or_init(|| recording_worker(history.clone(), Arc::clone(&server.task_observer)));
        let (reply, receipt) = oneshot::channel();
        if events.send(RecordingEvent { event, reply }).await.is_err() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        return receipt
            .await
            .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    append_agent_event(history, server.task_observer.get(), event, None).await
}

fn recording_worker(
    history: JobHistory,
    observer: Arc<OnceLock<AgentTaskObserver>>,
) -> mpsc::Sender<RecordingEvent> {
    let (events, mut pending) = mpsc::channel::<RecordingEvent>(8);
    tokio::spawn(async move {
        let mut warnings = RecordingWarnings::new();
        while let Some(RecordingEvent { event, reply }) = pending.recv().await {
            let response =
                append_agent_event(&history, observer.get(), event, Some(&mut warnings)).await;
            let _ = reply.send(response);
        }
    });
    events
}

async fn append_agent_event(
    history: &JobHistory,
    observer: Option<&AgentTaskObserver>,
    event: AgentHistoryEvent,
    mut warnings: Option<&mut RecordingWarnings>,
) -> Response {
    let task_activity = observer.map(|observer| {
        let activity = match &event.event {
            AgentHistoryPayload::TaskStarted { record, .. } => {
                AgentTaskActivity::Started { record: *record }
            }
            AgentHistoryPayload::TaskFinished { .. } => AgentTaskActivity::Finished,
            AgentHistoryPayload::ModelTurn { .. } | AgentHistoryPayload::ToolResult { .. } => {
                AgentTaskActivity::Progress
            }
        };
        (observer, event.task_id.clone(), activity)
    });
    let event_id = warnings.as_ref().map(|_| event.event_id.clone());
    match history.append_agent_event(event).await {
        Ok(AgentEventReceipt::Recorded) => {
            let recording_warning = match task_activity {
                Some((
                    observer,
                    task_id,
                    activity @ AgentTaskActivity::Started { record: true },
                )) => {
                    let observer = Arc::clone(observer);
                    tokio::task::spawn_blocking(move || observer(&task_id, activity))
                        .await
                        .unwrap_or_else(|_| Some("Recording service unavailable".to_owned()))
                }
                Some((observer, task_id, activity)) => observer(&task_id, activity),
                None => None,
            };
            if let Some((warnings, event_id)) = warnings.as_mut().zip(event_id)
                && let Some(warning) = &recording_warning
            {
                if warnings.len() == RECENT_RECORDING_WARNING_LIMIT {
                    warnings.pop_front();
                }
                warnings.push_back((event_id, warning.clone()));
            }
            Json(AgentHistoryEventReceipt { recording_warning }).into_response()
        }
        Ok(AgentEventReceipt::AlreadyRecorded) => {
            let recording_warning =
                warnings
                    .as_ref()
                    .zip(event_id)
                    .and_then(|(warnings, event_id)| {
                        warnings
                            .iter()
                            .find(|(id, _)| *id == event_id)
                            .map(|(_, warning)| warning.clone())
                    });
            Json(AgentHistoryEventReceipt { recording_warning }).into_response()
        }
        Ok(AgentEventReceipt::ConflictingId) => (
            StatusCode::CONFLICT,
            "History event identifier already belongs to a different event",
        )
            .into_response(),
        Err(error) => {
            tracing::error!(%error, "Cannot record agent history");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

async fn read_task_events(
    State(server): State<HistoryHttpState>,
    Path((task_id, after)): Path<(String, i64)>,
) -> Response {
    if !valid_identifier(&task_id) || after < 0 {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid task identifier or history cursor",
        )
            .into_response();
    }
    let Some(history) = server.job_history.get() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match history.task_events(task_id, after).await {
        Ok(page) => Json(page).into_response(),
        Err(error) => {
            tracing::error!(%error, "Cannot read agent history");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use hebbian_contracts::HistoryQuery;

    use super::*;

    fn state() -> HistoryHttpState {
        HistoryHttpState {
            job_history: Arc::new(OnceLock::new()),
            instance_id: String::new(),
            task_observer: Arc::new(OnceLock::new()),
            recording_events: Arc::default(),
            retired: CancellationToken::new(),
        }
    }

    async fn search(text: String) -> (StatusCode, String) {
        let query = HistoryQuery {
            text: Some(text),
            ..HistoryQuery::default()
        };
        let response = search_history(State(state()), Json(query)).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn search_text_of_512_multibyte_bytes_passes_the_length_check() {
        let han = '\u{68c0}';
        let text = format!("{}aa", han.to_string().repeat(170));
        assert_eq!(text.len(), 512);
        let (status, _) = search(text).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn search_text_of_513_bytes_is_refused_with_the_byte_limit() {
        let han = '\u{68c0}';
        let text = han.to_string().repeat(171);
        assert_eq!(text.len(), 513);
        let (status, body) = search(text).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "History search text is longer than 512 bytes (UTF-8)");
    }
}
