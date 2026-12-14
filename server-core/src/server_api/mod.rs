mod history_http;
mod http;
mod http_state;
mod job_http;
mod model_assets;
mod telemetry;

pub use history_http::AgentTaskActivity;
pub use http::{
    HttpListener, HttpScope, HttpServer, controller_trace_directories, download_archived_trace,
    health_routes, trace_directories,
};
pub use telemetry::{DiscardTelemetry, RunReplayWindow, RunTelemetry, RunUpdates};

#[derive(Clone)]
pub struct RequestTraceContext(pub hebbian_contracts::TraceContext);
