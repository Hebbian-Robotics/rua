mod admission;
mod artifact_workspace;
mod command_service;
mod commands;
mod compiled_jobs;
mod events;
mod executions;
mod history_http;
mod http;
mod http_state;
mod interlocks;
mod job_history;
mod job_http;
mod job_images;
mod job_service;
mod model_assets;
mod required_cameras;
mod runtime;
mod state;
mod submissions;
mod telemetry;

pub use history_http::AgentTaskActivity;
pub use http::{
    HttpListener, HttpScope, HttpServer, controller_trace_directories, trace_directories,
};
pub use job_images::JobCameraSource;
pub use state::{arm_state, server_state};
pub use telemetry::{DiscardTelemetry, RunReplayWindow, RunTelemetry, RunUpdates};

pub type AssignmentCheck = std::sync::Arc<dyn Fn() -> Result<(), &'static str> + Send + Sync>;

// WHY: The assignment authority may live in a database with its own blocking
// runtime. Leave async workers available for feedback, stops and shutdown.
pub async fn confirm_assignment(check: &AssignmentCheck) -> Result<(), &'static str> {
    let check = std::sync::Arc::clone(check);
    tokio::task::spawn_blocking(move || check())
        .await
        .map_err(|_| "Cannot confirm the controller configuration")?
}

const SHUTTING_DOWN: &str = "Server is shutting down";

fn parse_operation_id(
    value: &str,
) -> Result<submissions::OperationId, (axum::http::StatusCode, String)> {
    submissions::OperationId::parse(value).ok_or((
        axum::http::StatusCode::BAD_REQUEST,
        "Expected a UUID v4 operation ID".to_owned(),
    ))
}
