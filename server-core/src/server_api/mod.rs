mod history_http;
mod http;
mod http_error;
mod http_state;
mod job_http;
mod model_assets;
mod telemetry;

pub use http::{
    HttpListener, HttpScope, HttpServer, controller_trace_directories, download_archived_trace,
    health_routes, trace_directories,
};
pub use telemetry::{DiscardTelemetry, RunReplayWindow, RunTelemetry, RunUpdates};

#[derive(Clone)]
pub struct RequestTraceContext(pub hebbian_contracts::TraceContext);

pub const CONNECTION_HEADER: &str = "x-rua-connection";

const OPERATION_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

fn submission_context(
    trace: Option<axum::Extension<RequestTraceContext>>,
    headers: &axum::http::HeaderMap,
) -> crate::runtime::SubmissionContext {
    crate::runtime::SubmissionContext {
        trace: trace.map(|axum::Extension(trace)| trace.0),
        authority: crate::runtime::WorkAuthority::Client(
            headers
                .get(CONNECTION_HEADER)
                .and_then(|value| value.to_str().ok())
                // WHY: An unreadable ID cannot name a connected client, so it is
                // refused the same way as a missing one.
                .and_then(|id| id.to_owned().try_into().ok()),
        ),
    }
}
