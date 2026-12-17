use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use hebbian_contracts::{CompilationOutcome, CompiledJob, Job, SubmitJobRunRequest};

use super::http::{HttpFailure, OPERATION_WAIT, request_status};
use super::http_state::ServerHttpState;
use crate::runtime::{JobCompilation, JobError, SessionAuthorization};

impl From<JobError> for HttpFailure {
    fn from(error: JobError) -> Self {
        let status = match &error {
            JobError::Request(request) => request_status(*request),
            JobError::Unavailable(_) | JobError::HistoryUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            JobError::Cancelled
            | JobError::ConflictingRequest
            | JobError::PreviouslyRejected(_)
            | JobError::PreviouslySubmitted
            | JobError::IncompatibleCompilation
            | JobError::SessionRequired(_)
            | JobError::ExecutionRefused(_) => StatusCode::CONFLICT,
            JobError::MissingPurpose | JobError::InvalidDemonstrationLabel => {
                StatusCode::BAD_REQUEST
            }
            JobError::MissingCompilation | JobError::NotRetained => StatusCode::NOT_FOUND,
            JobError::Expired => StatusCode::GONE,
            JobError::CompilationRejected(_) => StatusCode::UNPROCESSABLE_ENTITY,
            JobError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, error.to_string())
    }
}

fn internal_failure(error: impl std::fmt::Display) -> HttpFailure {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

pub(super) async fn compile_job(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(source): Json<Job>,
) -> Result<Response, HttpFailure> {
    tokio::task::spawn_blocking(move || {
        let result = server_state.runtime.compile_job(source)?;
        Ok(match result {
            JobCompilation::Ready(artifact) => Json(CompilationOutcome::Compiled {
                artifact: &artifact.compilation,
            })
            .into_response(),
            JobCompilation::Rejected(diagnostics) => {
                Json(CompilationOutcome::<&CompiledJob>::Rejected { diagnostics }).into_response()
            }
        })
    })
    .await
    .map_err(internal_failure)?
}

pub(super) async fn import_compiled_job(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(artifact): Json<CompiledJob>,
) -> Result<Response, HttpFailure> {
    compile_job(State(server_state), Json(artifact.source)).await
}

pub(super) async fn inspect_compiled_job(
    State(server_state): State<Arc<ServerHttpState>>,
    Path(id): Path<String>,
) -> Result<Response, HttpFailure> {
    tokio::task::spawn_blocking(move || {
        server_state
            .runtime
            .lookup_compilation(&id)
            .map(|artifact| Json(&artifact.compilation).into_response())
            .map_err(HttpFailure::from)
    })
    .await
    .map_err(internal_failure)?
}

pub(super) async fn submit_job(
    State(server): State<Arc<ServerHttpState>>,
    authorization: Option<Extension<SessionAuthorization>>,
    trace: Option<Extension<super::RequestTraceContext>>,
    headers: axum::http::HeaderMap,
    Json(request): Json<SubmitJobRunRequest>,
) -> Result<Json<String>, HttpFailure> {
    server
        .runtime
        .submit_authorized_job_with_context(
            request,
            authorization.map(|Extension(guard)| guard),
            super::submission_context(trace, &headers),
        )
        .await
        .map(Json)
        .map_err(HttpFailure::from)
}

pub(super) async fn read_latest_job_run(
    State(server): State<Arc<ServerHttpState>>,
) -> Result<impl IntoResponse, HttpFailure> {
    Ok(Json(server.runtime.latest_job_run().await?))
}

fn retained_job_response<T: serde::Serialize>(result: Result<Option<T>, JobError>) -> Response {
    match result {
        Ok(Some(value)) => Json(value).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(JobError::HistoryUnavailable) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(error) => HttpFailure::from(error).into_response(),
    }
}

pub(super) async fn read_job_run(
    State(server): State<Arc<ServerHttpState>>,
    Path(id): Path<String>,
) -> Response {
    retained_job_response(server.runtime.job_run(&id).await)
}

pub(super) async fn read_execution_trace(
    State(server): State<Arc<ServerHttpState>>,
    Path(id): Path<String>,
) -> Response {
    retained_job_response(server.runtime.execution_trace(id).await)
}

pub(super) async fn read_job_camera_history(
    State(server): State<Arc<ServerHttpState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(server.runtime.camera_history(&id).await),
    )
}

pub(super) async fn wait_job_run_completion(
    State(server): State<Arc<ServerHttpState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, HttpFailure> {
    let terminal = server
        .runtime
        .wait_job_run_completion(&id, OPERATION_WAIT)
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(terminal)))
}

pub(super) async fn cancel_job_run(
    State(server): State<Arc<ServerHttpState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpFailure> {
    if server.runtime.cancel_job_run(&id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err((StatusCode::NOT_FOUND, "Job not found".to_owned()))
    }
}
