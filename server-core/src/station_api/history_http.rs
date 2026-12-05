use std::convert::Infallible;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{AgentHistoryEvent, HistoryQuery};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::http_state::StationHttpState;
use super::job_history::AgentEventReceipt;

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

pub(super) async fn stream_history_changes(
    State(station): State<Arc<StationHttpState>>,
) -> Response {
    let Some(history) = station.job_history.get() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut changes = history.subscribe();
    let (sender, receiver) = mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            // The first notice refreshes any history cached before this connection.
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
    });
    Sse::new(ReceiverStream::new(receiver))
        .keep_alive(KeepAlive::default())
        .into_response()
}

pub(super) async fn search_history(
    State(station): State<Arc<StationHttpState>>,
    Json(query): Json<HistoryQuery>,
) -> Response {
    if query
        .task_id
        .as_deref()
        .is_some_and(|id| !valid_identifier(id))
        || query.text.as_ref().is_some_and(|text| text.len() > 512)
    {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid task identifier or history search text",
        )
            .into_response();
    }
    let Some(history) = station.job_history.get() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match history.search(query, station.instance_id.clone()).await {
        Ok(matches) => Json(matches).into_response(),
        Err(error) => {
            tracing::error!(%error, "Cannot search history");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

pub(super) async fn record_agent_event(
    State(station): State<Arc<StationHttpState>>,
    Json(event): Json<AgentHistoryEvent>,
) -> Response {
    if !valid_identifier(&event.event_id) || !valid_identifier(&event.task_id) {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid history event or task identifier",
        )
            .into_response();
    }
    let Some(history) = station.job_history.get() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match history.append_agent_event(event).await {
        Ok(AgentEventReceipt::Recorded | AgentEventReceipt::AlreadyRecorded) => {
            StatusCode::NO_CONTENT.into_response()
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

pub(super) async fn read_task_events(
    State(station): State<Arc<StationHttpState>>,
    Path((task_id, after)): Path<(String, i64)>,
) -> Response {
    if !valid_identifier(&task_id) || after < 0 {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid task identifier or history cursor",
        )
            .into_response();
    }
    let Some(history) = station.job_history.get() else {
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
