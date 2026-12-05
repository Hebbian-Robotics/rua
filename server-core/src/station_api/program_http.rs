use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    CompilationOutcome, CompiledJob, ContinueJobRequest, Job, JobContinuation,
    RunCompiledJobRequest, SnapshotName, StartJobRequest,
};

use super::executions::ExecutionRefusal;
use super::http_state::{SHUTTING_DOWN, StationHttpState};
use super::job_history::JobEvent;
use super::programs::{
    COMPILATION_SCHEMA_VERSION, CompilationRetention, ProgramArtifact, ProgramCompilation,
};
use super::submissions::{
    OperationId, ProgramReservation, ProgramSubmissionError, ProgramSubmissionRequest,
    SubmissionCompletion, wait_for_outcome,
};

type HttpFailure = (StatusCode, String);

impl From<ProgramSubmissionError> for HttpFailure {
    fn from(error: ProgramSubmissionError) -> Self {
        match error {
            ProgramSubmissionError::Unavailable(detail) => {
                (StatusCode::SERVICE_UNAVAILABLE, detail.into())
            }
            ProgramSubmissionError::Cancelled => (
                StatusCode::CONFLICT,
                "Operation was cancelled before admission".into(),
            ),
            ProgramSubmissionError::PreviouslySubmitted => (
                StatusCode::CONFLICT,
                "This job ID was already submitted and will not execute again".into(),
            ),
            ProgramSubmissionError::InvalidDemonstrationLabel => (
                StatusCode::BAD_REQUEST,
                "A demonstration label must contain 1 to 200 characters and requires a manual lease".into(),
            ),
            ProgramSubmissionError::MissingCompilation => (
                StatusCode::NOT_FOUND,
                "Compilation artifact is unknown or expired; compile the saved source again".into(),
            ),
            ProgramSubmissionError::IncompatibleCompilation => (
                StatusCode::CONFLICT,
                "Compilation configuration changed; compile the saved source again".into(),
            ),
            ProgramSubmissionError::ExecutionRefused(refusal) => {
                (StatusCode::CONFLICT, refusal.to_string())
            }
            ProgramSubmissionError::CompilationRejected(diagnostic) => {
                (StatusCode::CONFLICT, diagnostic.to_string())
            }
            ProgramSubmissionError::Internal(detail) => internal_failure(detail),
        }
    }
}

fn station_links(
    station_state: &StationHttpState,
) -> Result<
    &std::collections::BTreeMap<String, crate::control_link::LinkHandle>,
    ProgramSubmissionError,
> {
    station_state
        .arms()
        .ok_or(ProgramSubmissionError::Unavailable(
            "Robot arms are not ready",
        ))
}

fn internal_failure(error: impl std::fmt::Display) -> HttpFailure {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

pub(crate) async fn compile_job(
    State(station_state): State<Arc<StationHttpState>>,
    Json(source): Json<Job>,
) -> Result<Response, HttpFailure> {
    tokio::task::spawn_blocking(move || {
        let result = station_state
            .compile_program(source, CompilationRetention::WithInspectionFiles)
            .map_err(internal_failure)?;
        Ok(match result {
            ProgramCompilation::Ready(artifact) => Json(CompilationOutcome::Compiled {
                artifact: &artifact.compilation,
            })
            .into_response(),
            ProgramCompilation::Rejected(diagnostic) => {
                Json(CompilationOutcome::<&CompiledJob>::Rejected {
                    diagnostics: vec![diagnostic],
                })
                .into_response()
            }
        })
    })
    .await
    .map_err(internal_failure)?
}

pub(crate) async fn import_compiled_job(
    State(station_state): State<Arc<StationHttpState>>,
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
                "Unsupported compilation schema. Compile the sequence using the current action schema to produce schema version {COMPILATION_SCHEMA_VERSION}."
            ),
        ));
    }
    let artifact = serde_json::from_value::<CompiledJob>(artifact)
        .map_err(|error| (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()))?;
    compile_job(State(station_state), Json(artifact.source)).await
}

pub(crate) async fn inspect_compiled_job(
    State(station_state): State<Arc<StationHttpState>>,
    Path(id): Path<String>,
) -> Result<Response, HttpFailure> {
    tokio::task::spawn_blocking(move || {
        station_state
            .lookup_compilation(&id)
            .map(|artifact| Json(&artifact.compilation).into_response())
            .map_err(HttpFailure::from)
    })
    .await
    .map_err(internal_failure)?
}

pub(crate) async fn execute_source(
    State(station_state): State<Arc<StationHttpState>>,
    Json(request): Json<StartJobRequest>,
) -> Result<Json<String>, HttpFailure> {
    submit_program(station_state, ProgramSubmissionRequest::Source(request)).await
}

pub(crate) async fn run_program(
    State(station_state): State<Arc<StationHttpState>>,
    Json(request): Json<RunCompiledJobRequest>,
) -> Result<Json<String>, HttpFailure> {
    submit_program(station_state, ProgramSubmissionRequest::Compiled(request)).await
}

pub(crate) async fn continue_execution(
    State(station_state): State<Arc<StationHttpState>>,
    Json(mut request): Json<ContinueJobRequest>,
) -> Result<Json<String>, HttpFailure> {
    let prior_id = station_state.execution_id(request.prior_execution_id)?;
    request.prior_execution_id = super::parse_operation_id(&prior_id)?.canonical_string();
    submit_program(station_state, ProgramSubmissionRequest::Continue(request)).await
}

async fn submit_program(
    station_state: Arc<StationHttpState>,
    request: ProgramSubmissionRequest,
) -> Result<Json<String>, HttpFailure> {
    let (instance_id, request_id) = request.submission_identity();
    station_state.require_station_instance(instance_id)?;
    let id = super::parse_operation_id(request_id)?;
    // INVARIANT: Start the worker in the reservation decision so a lost HTTP caller
    // cannot leave the reserved operation without a worker.
    let response = station_state
        .admission
        .clone()
        .decide(move |state| {
            let response = match state.operations.reserve_program(id, request.clone()) {
                ProgramReservation::Existing(outcome) => outcome,
                ProgramReservation::New {
                    outcome,
                    cancellation,
                } => SubmissionCompletion::start(
                    outcome,
                    ProgramSubmissionError::Internal(
                        "Program worker failed; outcome is unknown".into(),
                    ),
                    |completion| {
                        tokio::spawn(async move {
                            completion.publish(
                                execute_recorded_submission(
                                    station_state,
                                    id,
                                    request,
                                    cancellation,
                                )
                                .await,
                            );
                        });
                    },
                ),
                ProgramReservation::Cancelled => {
                    return Err(ProgramSubmissionError::Cancelled.into());
                }
                ProgramReservation::Conflict => {
                    return Err((
                        StatusCode::CONFLICT,
                        "Request identifier already belongs to different work".into(),
                    ));
                }
                ProgramReservation::Expired => {
                    return Err((
                        StatusCode::GONE,
                        "Submission outcome expired; this request will not be executed again"
                            .into(),
                    ));
                }
                ProgramReservation::Full => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Too many submissions are pending".into(),
                    ));
                }
            };
            Ok(response)
        })
        .await
        .map_err(|_| ProgramSubmissionError::Unavailable("Station admission is unavailable"))??;
    wait_for_outcome(response)
        .await
        .map_err(|_| internal_failure("Program submission worker stopped"))?
        .map(Json)
        .map_err(HttpFailure::from)
}

async fn execute_recorded_submission(
    station_state: Arc<StationHttpState>,
    id: OperationId,
    request: ProgramSubmissionRequest,
    cancellation: tokio::sync::watch::Sender<bool>,
) -> Result<String, ProgramSubmissionError> {
    let history = station_state.job_history.get().cloned();
    let operator = station_state
        .lease_link()
        .and_then(|link| link.job_operator(request.lease_token()));
    let demonstration_label = match &request {
        ProgramSubmissionRequest::Source(source) => source
            .demonstration_label
            .as_ref()
            .map(|label| label.trim().to_owned()),
        ProgramSubmissionRequest::Continue(_) | ProgramSubmissionRequest::Compiled(_) => None,
    };
    if demonstration_label
        .as_ref()
        .is_some_and(|label| label.is_empty() || label.chars().count() > 200)
        || (demonstration_label.is_some()
            && !operator
                .as_ref()
                .is_some_and(|operator| operator.holder == hebbian_contracts::LeaseHolder::Manual))
    {
        return Err(ProgramSubmissionError::InvalidDemonstrationLabel);
    }
    if let Some(history) = &history
        && !history
            .reserve(
                id,
                station_state.instance_id.clone(),
                hebbian_contracts::JobSubmissionRecord {
                    request: request.saved_request(),
                    operator,
                    demonstration_label,
                    trace_context: request.trace_context(),
                },
            )
            .await
            .map_err(|error| history_unavailable(&error))?
    {
        return Err(ProgramSubmissionError::PreviouslySubmitted);
    }
    let result = execute_submission(station_state, id, request, cancellation).await;
    if let (Some(history), Err(error)) = (history, &result) {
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

fn history_unavailable(error: &anyhow::Error) -> ProgramSubmissionError {
    tracing::error!(%error, "Cannot write job history");
    ProgramSubmissionError::Unavailable("Job history is unavailable")
}

async fn execute_submission(
    station_state: Arc<StationHttpState>,
    operation_id: OperationId,
    request: ProgramSubmissionRequest,
    cancellation: tokio::sync::watch::Sender<bool>,
) -> Result<String, ProgramSubmissionError> {
    check_admission(&station_state)?;
    let links = station_links(&station_state)?.clone();
    let await_first_admission = matches!(&request,
        ProgramSubmissionRequest::Source(source) if source.await_first_admission
    );
    let trace_context = request.trace_context().and_then(|context| context.trace);
    let prepared = prepare_submission(Arc::clone(&station_state), request).await?;
    let history = station_state.job_history.get().cloned();
    if let Some(history) = &history {
        history
            .append(
                operation_id.canonical_string(),
                JobEvent::Compiled(Box::new(prepared.artifact.compilation.clone())),
            )
            .await
            .map_err(|error| history_unavailable(&error))?;
    }
    let owner = station_state.admission.clone();
    let (id, first_admission) = station_state
        .admission
        .clone()
        .decide(move |state| {
            check_admission(&station_state)?;
            if *cancellation.borrow() {
                return Err(ProgramSubmissionError::Cancelled);
            }
            let id = operation_id.canonical_string();
            let super::runtime::StartedJob {
                progress,
                first_admission,
            } = super::runtime::run_compiled_program(
                owner,
                &mut state.executions,
                &links,
                super::runtime::ProgramStart {
                    id: id.clone(),
                    token: prepared.lease_token,
                    cancellation,
                    artifact: prepared.artifact,
                    expected_revisions: prepared.expected_revisions,
                    continuation: prepared.continuation,
                    await_first_admission,
                    history,
                    trace_context,
                },
            )
            .map_err(ProgramSubmissionError::ExecutionRefused)?;
            state.operations.track_program(operation_id, &progress);
            let updates = progress.subscribe();
            let record = updates.borrow().clone();
            state.publish_execution(record);
            if !prepared.capture_cameras.is_empty() {
                station_state.job_images.start(
                    id.clone(),
                    updates,
                    prepared.capture_cameras,
                    station_state.job_cameras.get().cloned(),
                );
            }
            Ok::<_, ProgramSubmissionError>((id, first_admission))
        })
        .await
        .map_err(|_| ProgramSubmissionError::Unavailable("Station admission is unavailable"))??;
    if let Some(first_admission) = first_admission {
        // INVARIANT: The worker drops the notification after publishing a terminal failure.
        let _ = first_admission.await;
    }
    Ok(id)
}

struct PreparedProgram {
    lease_token: String,
    artifact: Arc<ProgramArtifact>,
    expected_revisions: BTreeMap<String, u64>,
    continuation: Option<JobContinuation>,
    capture_cameras: Vec<SnapshotName>,
}

async fn prepare_submission(
    station_state: Arc<StationHttpState>,
    request: ProgramSubmissionRequest,
) -> Result<PreparedProgram, ProgramSubmissionError> {
    let (source, lease_token, capture_cameras, continuation) = match request {
        ProgramSubmissionRequest::Source(request) => (
            request.job,
            request.lease_token,
            request.capture_cameras,
            None,
        ),
        ProgramSubmissionRequest::Continue(request) => {
            let prior = station_state
                .admission
                .decide(move |state| state.executions.lookup(&request.prior_execution_id))
                .await
                .map_err(|_| {
                    ProgramSubmissionError::Unavailable("Station admission is unavailable")
                })?
                .ok_or(ProgramSubmissionError::ExecutionRefused(
                    ExecutionRefusal::PriorUnknown,
                ))?;
            let (source, continuation) =
                super::runtime::revise_remaining_steps(prior, request.remaining)
                    .map_err(ProgramSubmissionError::ExecutionRefused)?;
            (
                source,
                request.lease_token,
                request.capture_cameras,
                Some(continuation),
            )
        }
        ProgramSubmissionRequest::Compiled(request) => {
            return tokio::task::spawn_blocking(move || {
                let artifact = station_state.lookup_compilation(&request.compilation_id)?;
                Ok(PreparedProgram {
                    lease_token: request.lease_token,
                    artifact,
                    expected_revisions: request.expected_revisions,
                    continuation: request.continuation,
                    capture_cameras: Vec::new(),
                })
            })
            .await
            .map_err(|error| ProgramSubmissionError::Internal(error.to_string()))?;
        }
    };
    tokio::task::spawn_blocking(move || {
        let expected_revisions = source.expected_revisions.clone();
        match station_state
            .compile_program(source, CompilationRetention::InMemory)
            .map_err(|error| ProgramSubmissionError::Internal(format!("{error:#}")))?
        {
            ProgramCompilation::Ready(artifact) => Ok(PreparedProgram {
                lease_token,
                artifact,
                expected_revisions,
                continuation,
                capture_cameras,
            }),
            ProgramCompilation::Rejected(diagnostic) => {
                Err(ProgramSubmissionError::CompilationRejected(diagnostic))
            }
        }
    })
    .await
    .map_err(|error| ProgramSubmissionError::Internal(error.to_string()))?
}

fn check_admission(station_state: &StationHttpState) -> Result<(), ProgramSubmissionError> {
    if station_state.is_shutting_down() {
        return Err(ProgramSubmissionError::Unavailable(SHUTTING_DOWN));
    }
    Ok(())
}
