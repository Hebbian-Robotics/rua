use std::collections::BTreeMap;
use std::sync::Arc;
use tracing::Instrument as _;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    CompilationOutcome, CompiledJob, ContinueJobRequest, Job, RunCompiledJobRequest, SnapshotName,
    StartJobRequest,
};

use super::compiled_jobs::{
    COMPILATION_SCHEMA_VERSION, CompilationRetention, JobCompilation, RetainedJobArtifact,
};
use super::executions::ExecutionRefusal;
use super::http_state::ServerHttpState;
use super::job_history::JobEvent;
use super::submissions::{
    JobReservation, JobSubmissionError, JobSubmissionRequest, OperationId, SubmissionCompletion,
    wait_for_outcome,
};

type HttpFailure = (StatusCode, String);

impl From<JobSubmissionError> for HttpFailure {
    fn from(error: JobSubmissionError) -> Self {
        match error {
            JobSubmissionError::Unavailable(detail) => {
                (StatusCode::SERVICE_UNAVAILABLE, detail.into())
            }
            JobSubmissionError::Cancelled => (
                StatusCode::CONFLICT,
                "Operation was cancelled before admission".into(),
            ),
            JobSubmissionError::PreviouslyRejected(detail) => (StatusCode::CONFLICT, detail),
            JobSubmissionError::PreviouslySubmitted => (
                StatusCode::CONFLICT,
                "This job ID was already submitted and will not execute again".into(),
            ),
            JobSubmissionError::MissingPurpose => {
                (StatusCode::BAD_REQUEST, "A job needs a purpose".into())
            }
            JobSubmissionError::InvalidDemonstrationLabel => (
                StatusCode::BAD_REQUEST,
                "A demonstration label must contain 1 to 200 characters".into(),
            ),
            JobSubmissionError::MissingCompilation => (
                StatusCode::NOT_FOUND,
                "Compilation artifact is unknown or expired; compile the saved source again".into(),
            ),
            JobSubmissionError::IncompatibleCompilation => (
                StatusCode::CONFLICT,
                "Compilation configuration changed; compile the saved source again".into(),
            ),
            JobSubmissionError::ExecutionRefused(refusal) => {
                (StatusCode::CONFLICT, refusal.to_string())
            }
            JobSubmissionError::CompilationRejected(diagnostics) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                diagnostics
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            JobSubmissionError::Internal(detail) => internal_failure(detail),
        }
    }
}

fn server_links(
    server_state: &ServerHttpState,
) -> Result<&std::collections::BTreeMap<String, crate::control_link::LinkHandle>, JobSubmissionError>
{
    server_state
        .arms()
        .ok_or(JobSubmissionError::Unavailable("Robot arms are not ready"))
}

fn internal_failure(error: impl std::fmt::Display) -> HttpFailure {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

pub(crate) async fn compile_job(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(source): Json<Job>,
) -> Result<Response, HttpFailure> {
    tokio::task::spawn_blocking(move || {
        let result = server_state
            .compile_job(source, CompilationRetention::WithInspectionFiles)
            .map_err(internal_failure)?;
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

pub(crate) async fn import_compiled_job(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(artifact): Json<serde_json::Value>,
) -> Result<Response, HttpFailure> {
    if artifact
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        != Some(u64::from(COMPILATION_SCHEMA_VERSION))
    {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "Unsupported compilation schema. Compile the job using the current action schema to produce schema version {COMPILATION_SCHEMA_VERSION}."
            ),
        ));
    }
    let artifact = serde_json::from_value::<CompiledJob>(artifact)
        .map_err(|error| (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()))?;
    compile_job(State(server_state), Json(artifact.source)).await
}

pub(crate) async fn inspect_compiled_job(
    State(server_state): State<Arc<ServerHttpState>>,
    Path(id): Path<String>,
) -> Result<Response, HttpFailure> {
    tokio::task::spawn_blocking(move || {
        server_state
            .lookup_compilation(&id)
            .map(|artifact| Json(&artifact.compilation).into_response())
            .map_err(HttpFailure::from)
    })
    .await
    .map_err(internal_failure)?
}

pub(crate) async fn execute_source(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(request): Json<StartJobRequest>,
) -> Result<Json<String>, HttpFailure> {
    submit_job(server_state, JobSubmissionRequest::Source(request)).await
}

pub(crate) async fn run_compiled_job(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(request): Json<RunCompiledJobRequest>,
) -> Result<Json<String>, HttpFailure> {
    submit_job(server_state, JobSubmissionRequest::Compiled(request)).await
}

pub(crate) async fn continue_execution(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(mut request): Json<ContinueJobRequest>,
) -> Result<Json<String>, HttpFailure> {
    request.prior_job_run_id =
        super::parse_operation_id(&request.prior_job_run_id)?.canonical_string();
    submit_job(server_state, JobSubmissionRequest::Continue(request)).await
}

async fn submit_job(
    server_state: Arc<ServerHttpState>,
    request: JobSubmissionRequest,
) -> Result<Json<String>, HttpFailure> {
    let id = super::parse_operation_id(request.request_id())?;
    // INVARIANT: Start the worker in the reservation decision so a lost HTTP caller
    // cannot leave the reserved operation without a worker.
    let replay_server = Arc::clone(&server_state);
    let replay_request = request.clone();
    let response = server_state
        .admission
        .clone()
        .decide(move |state| {
            let response = match state.operations.reserve_job(id, request.clone()) {
                JobReservation::Existing(outcome) => outcome,
                JobReservation::New {
                    outcome,
                    cancellation,
                } => SubmissionCompletion::start(
                    outcome,
                    JobSubmissionError::Internal("Job worker failed; outcome is unknown".into()),
                    |completion| {
                        let span = tracing::info_span!(target: "rua::jobs", "job.submit", run_id = %id.canonical_string());
                        tokio::spawn(async move {
                            completion.publish(
                                execute_recorded_submission(
                                    server_state,
                                    id,
                                    request,
                                    cancellation,
                                )
                                .await,
                            );
                        }.instrument(span));
                    },
                ),
                JobReservation::Cancelled => {
                    return Ok(Err(JobSubmissionError::Cancelled.into()));
                }
                JobReservation::Conflict => {
                    return Err((
                        StatusCode::CONFLICT,
                        "Request identifier already belongs to different work".into(),
                    ));
                }
                JobReservation::Expired => {
                    return Ok(Err((StatusCode::GONE, "Submission outcome expired".into())));
                }
                JobReservation::Full => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Too many submissions are pending".into(),
                    ));
                }
            };
            Ok(Ok(response))
        })
        .await
        .map_err(|_| JobSubmissionError::Unavailable("Server admission is unavailable"))??;
    let response = match response {
        Ok(response) => response,
        Err(unsaved_failure) => {
            if let Some(history) = replay_server.job_history.get()
                && let Some(id) = saved_submission(history, &replay_server, id, &replay_request)
                    .await
                    .map_err(HttpFailure::from)?
            {
                return Ok(Json(id));
            }
            return Err(unsaved_failure);
        }
    };
    wait_for_outcome(response)
        .await
        .map_err(|_| internal_failure("Job submission worker stopped"))?
        .map(Json)
        .map_err(HttpFailure::from)
}

async fn execute_recorded_submission(
    server_state: Arc<ServerHttpState>,
    id: OperationId,
    request: JobSubmissionRequest,
    cancellation: tokio::sync::watch::Sender<bool>,
) -> Result<String, JobSubmissionError> {
    let purpose = request.purpose().trim();
    if purpose.is_empty() {
        return Err(JobSubmissionError::MissingPurpose);
    }
    let history =
        server_state
            .job_history
            .get()
            .cloned()
            .ok_or(JobSubmissionError::Unavailable(
                "Durable job history is required to execute jobs",
            ))?;
    let operator = match &request {
        JobSubmissionRequest::Source(source) => source.operator.clone(),
        JobSubmissionRequest::Continue(_) | JobSubmissionRequest::Compiled(_) => None,
    };
    let demonstration_label = match &request {
        JobSubmissionRequest::Source(source) => source
            .demonstration_label
            .as_ref()
            .map(|label| label.trim().to_owned()),
        JobSubmissionRequest::Continue(_) | JobSubmissionRequest::Compiled(_) => None,
    };
    if demonstration_label
        .as_ref()
        .is_some_and(|label| label.is_empty() || label.chars().count() > 200)
    {
        return Err(JobSubmissionError::InvalidDemonstrationLabel);
    }
    let request_fingerprint = request
        .fingerprint()
        .map_err(|error| JobSubmissionError::Internal(error.to_string()))?;
    if !history
        .reserve(
            id,
            server_state.instance_id.clone(),
            hebbian_contracts::JobSubmissionRecord {
                request_fingerprint: Some(request_fingerprint),
                request: request.saved_request(),
                purpose: Some(purpose.to_owned()),
                operator,
                demonstration_label,
                trace_context: request.trace_context(),
            },
        )
        .await
        .map_err(|error| history_unavailable(&error))?
    {
        return saved_submission(&history, &server_state, id, &request)
            .await?
            .ok_or(JobSubmissionError::PreviouslySubmitted);
    }
    let result = execute_submission(server_state, id, request, cancellation, history.clone()).await;
    if let Err(error) = &result {
        let (_, detail) = HttpFailure::from(error.clone());
        if let Err(error) = history
            .append(id.canonical_string(), JobEvent::Rejected(detail))
            .await
        {
            tracing::error!(%error, "Cannot persist job rejection");
        }
    }
    result
}

async fn saved_submission(
    history: &super::job_history::JobHistory,
    server_state: &ServerHttpState,
    id: OperationId,
    request: &JobSubmissionRequest,
) -> Result<Option<String>, JobSubmissionError> {
    let run_id = id.canonical_string();
    let Some(trace) = history
        .execution_trace(run_id.clone(), server_state.instance_id.clone())
        .await
        .map_err(|error| history_unavailable(&error))?
    else {
        return Ok(None);
    };
    let fingerprint = request
        .fingerprint()
        .map_err(|error| JobSubmissionError::Internal(error.to_string()))?;
    if trace
        .submission
        .as_ref()
        .and_then(|submission| submission.request_fingerprint.as_deref())
        != Some(fingerprint.as_str())
    {
        return Err(JobSubmissionError::PreviouslySubmitted);
    }
    if trace.run.is_some() {
        return Ok(Some(run_id));
    }
    Err(trace.rejection.map_or(
        JobSubmissionError::PreviouslySubmitted,
        JobSubmissionError::PreviouslyRejected,
    ))
}

fn history_unavailable(error: &anyhow::Error) -> JobSubmissionError {
    tracing::error!(%error, "Cannot write job history");
    JobSubmissionError::Unavailable("Job history is unavailable")
}

async fn execute_submission(
    server_state: Arc<ServerHttpState>,
    operation_id: OperationId,
    request: JobSubmissionRequest,
    cancellation: tokio::sync::watch::Sender<bool>,
    history: super::job_history::JobHistory,
) -> Result<String, JobSubmissionError> {
    server_state.jobs.check_accepting_jobs()?;
    let links = server_links(&server_state)?.clone();
    let required_cameras = match &request {
        JobSubmissionRequest::Source(request) => request.required_cameras.clone(),
        JobSubmissionRequest::Continue(request) => request.required_cameras.clone(),
        JobSubmissionRequest::Compiled(request) => request.required_cameras.clone(),
    };
    let trace_context = request.trace_context().and_then(|context| context.trace);
    let prepared = prepare_submission(Arc::clone(&server_state), request).await?;
    let camera_checks = super::job_service::RunCameraChecks::new(
        required_cameras,
        server_state.camera_inventory.get().cloned(),
    )
    .await;
    history
        .append(
            operation_id.canonical_string(),
            JobEvent::Compiled(Box::new(prepared.artifact.compilation.clone())),
        )
        .await
        .map_err(|error| history_unavailable(&error))?;
    let prior_run = match prepared.prior_job_run_id {
        Some(prior_job_run_id) => Some(find_prior_job(&server_state, prior_job_run_id).await?),
        None => None,
    };
    Arc::clone(&server_state.jobs)
        .start_job(
            &server_state.admission,
            links,
            super::runtime::JobStart {
                operation_id,
                camera_checks,
                cancellation,
                artifact: prepared.artifact,
                expected_revisions: prepared.expected_revisions,
                prior_run,
                history,
                trace_context,
            },
            prepared.capture_cameras,
        )
        .await?;
    Ok(operation_id.canonical_string())
}

async fn find_prior_job(
    server: &ServerHttpState,
    id: String,
) -> Result<hebbian_contracts::JobRun, JobSubmissionError> {
    if let Some(run) = server
        .admission
        .find_job_run(id.clone())
        .await
        .map_err(|_| JobSubmissionError::Unavailable("Server admission is unavailable"))?
    {
        return Ok(run);
    }
    if let Some(history) = server.job_history.get()
        && let Some(run) = history
            .inspect_run(id, server.instance_id.clone())
            .await
            .map_err(|error| history_unavailable(&error))?
    {
        return Ok(run);
    }
    Err(JobSubmissionError::ExecutionRefused(
        ExecutionRefusal::PriorUnknown,
    ))
}

struct PreparedJob {
    artifact: Arc<RetainedJobArtifact>,
    expected_revisions: BTreeMap<String, u64>,
    prior_job_run_id: Option<String>,
    capture_cameras: Vec<SnapshotName>,
}

async fn prepare_submission(
    server_state: Arc<ServerHttpState>,
    request: JobSubmissionRequest,
) -> Result<PreparedJob, JobSubmissionError> {
    let (source, expected_revisions, capture_cameras, prior_job_run_id) = match request {
        JobSubmissionRequest::Source(request) => (
            request.job,
            request.expected_revisions,
            request.capture_cameras,
            None,
        ),
        JobSubmissionRequest::Continue(request) => (
            request.remaining,
            request.expected_revisions,
            request.capture_cameras,
            Some(request.prior_job_run_id),
        ),
        JobSubmissionRequest::Compiled(request) => {
            return tokio::task::spawn_blocking(move || {
                let artifact = server_state.lookup_compilation(&request.compilation_id)?;
                Ok(PreparedJob {
                    artifact,
                    expected_revisions: request.expected_revisions,
                    prior_job_run_id: request.prior_job_run_id,
                    capture_cameras: Vec::new(),
                })
            })
            .await
            .map_err(|error| JobSubmissionError::Internal(error.to_string()))?;
        }
    };
    tokio::task::spawn_blocking(move || {
        match server_state
            .compile_job(source, CompilationRetention::InMemory)
            .map_err(|error| JobSubmissionError::Internal(format!("{error:#}")))?
        {
            JobCompilation::Ready(artifact) => Ok(PreparedJob {
                artifact,
                expected_revisions,
                prior_job_run_id,
                capture_cameras,
            }),
            JobCompilation::Rejected(diagnostics) => {
                Err(JobSubmissionError::CompilationRejected(diagnostics))
            }
        }
    })
    .await
    .map_err(|error| JobSubmissionError::Internal(error.to_string()))?
}
