use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use hebbian_contracts::{JobProgram, SubmitJobRunRequest};
use tracing::Instrument as _;

use super::compiled_jobs::CompilationRetention;
use super::history::JobEvent;
use super::submissions::{JobReservation, OperationId, SubmissionCompletion, wait_for_outcome};
use super::{
    ExecutionRefusal, JobCompilation, JobError, JobHistory, JobRuntime, RetainedJobArtifact,
    SubmissionContext, WorkAuthority,
};

type SubmissionGenerations =
    BTreeMap<String, hebbian_rua_controller::motion_authority::GenerationTicket>;

#[derive(Clone)]
pub struct SessionAuthorization(
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>,
);

impl SessionAuthorization {
    pub fn new<Check, Outcome>(check: Check) -> Self
    where
        Check: Fn() -> Outcome + Send + Sync + 'static,
        Outcome: Future<Output = bool> + Send + 'static,
    {
        Self(Arc::new(move || Box::pin(check())))
    }

    pub async fn is_valid(&self) -> bool {
        (self.0)().await
    }
}

impl JobRuntime {
    // INVARIANT: A stop or a controller replacement during compilation, camera
    // checks, or a history write must not authorize the request on a new session.
    fn capture_generations(&self) -> Result<SubmissionGenerations, JobError> {
        Ok(self
            .assigned_control_groups()?
            .links
            .iter()
            .map(|(name, link)| (name.clone(), link.submission_generation()))
            .collect())
    }

    pub async fn submit_job(
        self: &Arc<Self>,
        request: SubmitJobRunRequest,
    ) -> Result<String, JobError> {
        self.submit_authorized_job(request, None).await
    }

    pub async fn submit_authorized_job(
        self: &Arc<Self>,
        request: SubmitJobRunRequest,
        authorization: Option<SessionAuthorization>,
    ) -> Result<String, JobError> {
        self.submit_authorized_job_with_context(
            request,
            authorization,
            SubmissionContext::default(),
        )
        .await
    }

    pub(crate) async fn submit_authorized_job_with_context(
        self: &Arc<Self>,
        mut request: SubmitJobRunRequest,
        authorization: Option<SessionAuthorization>,
        context: SubmissionContext,
    ) -> Result<String, JobError> {
        self.require_server_instance(&request.server_instance_id)?;
        let id = OperationId::try_from(request.request_id.as_str())?;
        request.request_id = id.canonical_string();
        match &mut request.program {
            JobProgram::Interactive { .. }
            | JobProgram::Source { .. }
            | JobProgram::Compiled {
                continuation: None, ..
            } => {}
            JobProgram::Continue {
                prior_job_run_id, ..
            }
            | JobProgram::Compiled {
                continuation:
                    Some(hebbian_contracts::JobContinuation {
                        prior_job_run_id, ..
                    }),
                ..
            } => {
                *prior_job_run_id =
                    OperationId::try_from(prior_job_run_id.as_str())?.canonical_string();
            }
        }

        let generations = self.capture_generations().map(|mut generations| {
            if let WorkAuthority::ReturnHome {
                control_group,
                ticket,
            } = &context.authority
            {
                generations.insert(control_group.clone(), ticket.clone());
            }
            generations
        });
        let runtime = Arc::clone(self);
        let request = Arc::new(request);
        let submission = Arc::clone(&request);
        let parent = tracing::Span::current();
        // INVARIANT: Start the worker inside the reservation decision. A caller
        // dropping its future must never leave a reservation without a worker.
        let decision = self
            .admission
            .with_operations(move |operations| {
                match operations.reserve_job(id, Arc::clone(&submission)) {
                    JobReservation::Existing(outcome) => Ok(outcome),
                    JobReservation::New {
                        outcome,
                        cancellation,
                    } => {
                        let span = tracing::info_span!(
                            target: "rua::jobs", parent: &parent, "job.submit", run_id = %id.canonical_string()
                        );
                        Ok(SubmissionCompletion::start(
                            outcome,
                            JobError::Internal("Job worker failed; outcome is unknown".into()),
                            |completion| {
                                let worker = run_submission(
                                    runtime,
                                    id,
                                    submission,
                                    cancellation,
                                    generations,
                                    (authorization, context),
                                    completion,
                                );
                                tokio::spawn(worker.instrument(span));
                            },
                        ))
                    }
                    JobReservation::Cancelled => Err(JobError::Cancelled),
                    JobReservation::Conflict => Err(JobError::ConflictingRequest),
                    JobReservation::Expired => Err(JobError::Expired),
                    JobReservation::Full => {
                        Err(JobError::Unavailable("Too many submissions are pending"))
                    }
                }
            })
            .await?;
        match decision {
            Ok(response) => wait_for_outcome(response)
                .await
                .map_err(|_| JobError::Internal("Job submission worker stopped".into()))?,
            Err(error @ (JobError::Cancelled | JobError::Expired)) => {
                if let Some(history) = self.history()
                    && let Some(saved) = saved_submission(history, self, id, &request).await?
                {
                    return Ok(saved);
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

async fn run_submission(
    runtime: Arc<JobRuntime>,
    id: OperationId,
    request: Arc<SubmitJobRunRequest>,
    cancellation: tokio::sync::watch::Sender<bool>,
    generations: Result<SubmissionGenerations, JobError>,
    (authorization, context): (Option<SessionAuthorization>, SubmissionContext),
    completion: SubmissionCompletion<String, JobError>,
) {
    let shared_job = authorization.is_some();
    let work_cancellation = cancellation.clone();
    let work = async move {
        let result = execute_recorded_submission(
            Arc::clone(&runtime),
            id,
            &request,
            work_cancellation.clone(),
            generations,
            context,
        )
        .await;
        let job_id = result.as_ref().ok().filter(|_| shared_job).cloned();
        completion.publish(result);
        if let Some(job_id) = job_id {
            while let Ok(None) = runtime
                .wait_job_run_completion(&job_id, Duration::from_secs(60))
                .await
            {}
            work_cancellation.send_replace(true);
        }
    };
    let Some(authorization) = authorization else {
        work.await;
        return;
    };
    tokio::pin!(work);
    tokio::select! {
        () = &mut work => {}
        () = monitor_authorization(authorization, cancellation) => work.await,
    }
}

async fn monitor_authorization(
    authorization: SessionAuthorization,
    cancellation: tokio::sync::watch::Sender<bool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if !authorization.is_valid().await {
            cancellation.send_replace(true);
            return;
        }
    }
}

async fn execute_recorded_submission(
    runtime: Arc<JobRuntime>,
    id: OperationId,
    request: &SubmitJobRunRequest,
    cancellation: tokio::sync::watch::Sender<bool>,
    generations: Result<SubmissionGenerations, JobError>,
    context: SubmissionContext,
) -> Result<String, JobError> {
    let trace_context = motion_trace_context(request, context.trace.clone());
    let purpose = request.purpose.trim();
    if purpose.is_empty() {
        return Err(JobError::MissingPurpose);
    }
    let history = runtime
        .job_history
        .get()
        .cloned()
        .ok_or(JobError::Unavailable(
            "Durable job history is required to execute jobs",
        ))?;
    let operator = request.operator.clone();
    let demonstration_label = request
        .demonstration_label
        .as_ref()
        .map(|label| label.trim().to_owned());
    if demonstration_label
        .as_ref()
        .is_some_and(|label| label.is_empty() || label.chars().count() > 200)
    {
        return Err(JobError::InvalidDemonstrationLabel);
    }
    let request_fingerprint = super::submissions::job_request_fingerprint(request)
        .map_err(|error| JobError::Internal(error.to_string()))?;
    if !history
        .reserve(
            id,
            runtime.instance_id.clone(),
            hebbian_contracts::JobSubmissionRecord {
                request_fingerprint,
                request: hebbian_contracts::RecordedJobRequest {
                    program: request.program.clone(),
                    expected_revisions: request.expected_revisions.clone(),
                    await_first_admission: request.await_first_admission,
                    capture_cameras: request.capture_cameras.clone(),
                    required_cameras: request.required_cameras.clone(),
                },
                purpose: purpose.to_owned(),
                operator,
                demonstration_label,
                trace_context: trace_context.clone(),
            },
        )
        .await
        .map_err(|error| history_unavailable(&error))?
    {
        return saved_submission(&history, &runtime, id, request)
            .await?
            .ok_or(JobError::PreviouslySubmitted);
    }
    // WHY: A retry can still return a previous outcome while the assignment
    // is unavailable. Only a new operation needs current authority.
    // INVARIANT: Check the connection once. A job accepted before its session
    // began to end runs to completion.
    // A client cannot connect while the robot is unavailable, so report that first.
    let admitted = runtime
        .ensure_assignment_ready()
        .await
        .map_err(JobError::Unavailable)
        .and_then(|()| {
            runtime
                .ensure_connected(&context)
                .map_err(JobError::SessionRequired)
        })
        .and(generations);
    let result = match admitted {
        Ok(generations) if matches!(request.program, JobProgram::Interactive { .. }) => {
            runtime
                .start_interactive(
                    id,
                    request,
                    cancellation.subscribe(),
                    history.clone(),
                    generations,
                    context,
                )
                .await
        }
        Ok(generations) => {
            execute_submission(
                runtime,
                id,
                request,
                cancellation,
                history.clone(),
                generations,
                trace_context.and_then(|context| context.trace),
            )
            .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        let detail = error.to_string();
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
    history: &JobHistory,
    runtime: &JobRuntime,
    id: OperationId,
    request: &SubmitJobRunRequest,
) -> Result<Option<String>, JobError> {
    let run_id = id.canonical_string();
    let Some(trace) = history
        .execution_trace(run_id.clone(), runtime.instance_id.clone())
        .await
        .map_err(|error| history_unavailable(&error))?
    else {
        return Ok(None);
    };
    let fingerprint = super::submissions::job_request_fingerprint(request)
        .map_err(|error| JobError::Internal(error.to_string()))?;
    if trace.submission.request_fingerprint != fingerprint {
        return Err(JobError::PreviouslySubmitted);
    }
    if trace.run.is_some() {
        return Ok(Some(run_id));
    }
    Err(trace
        .rejection
        .map_or(JobError::PreviouslySubmitted, JobError::PreviouslyRejected))
}

fn history_unavailable(error: &anyhow::Error) -> JobError {
    tracing::error!(%error, "Cannot write job history");
    JobError::HistoryUnavailable
}

async fn execute_submission(
    runtime: Arc<JobRuntime>,
    operation_id: OperationId,
    request: &SubmitJobRunRequest,
    cancellation: tokio::sync::watch::Sender<bool>,
    history: JobHistory,
    generations: SubmissionGenerations,
    trace_context: Option<hebbian_contracts::TraceContext>,
) -> Result<String, JobError> {
    runtime.check_accepting_jobs()?;
    let assignment = runtime.assigned_control_groups()?;
    let prepared = {
        let runtime = Arc::clone(&runtime);
        let program = request.program.clone();
        tokio::task::spawn_blocking(move || prepare_submission(&runtime, program))
            .await
            .map_err(|error| JobError::Internal(error.to_string()))??
    };
    let camera_checks = super::required_cameras::RequiredCameras::monitor(
        request.required_cameras.clone(),
        runtime.camera_inventory.get().cloned(),
    )
    .await;
    history
        .append(
            operation_id.canonical_string(),
            JobEvent::Compiled(Box::new(prepared.artifact.compilation.clone())),
        )
        .await
        .map_err(|error| history_unavailable(&error))?;
    let prior_run = match prepared.prior_job {
        Some((prior_job_run_id, expected_attempted_steps)) => {
            let prior = runtime.find_prior_job(prior_job_run_id).await?;
            if !prior.phase.is_active()
                && expected_attempted_steps
                    .is_some_and(|expected| expected != prior.first_unattempted_step())
            {
                return Err(JobError::ExecutionRefused(
                    ExecutionRefusal::PriorAttemptCountChanged,
                ));
            }
            Some(prior)
        }
        None => None,
    };
    runtime
        .ensure_assignment_ready()
        .await
        .map_err(JobError::Unavailable)?;
    runtime
        .start_job(
            assignment.links.clone(),
            super::executor::JobStart {
                operation_id,
                generations,
                motion_authority: Arc::clone(&assignment.authority),
                camera_checks,
                cancellation,
                artifact: prepared.artifact,
                expected_revisions: request.expected_revisions.clone(),
                prior_run,
                history,
                trace_context,
            },
            request.capture_cameras.clone(),
            request.await_first_admission,
        )
        .await?;
    Ok(operation_id.canonical_string())
}

fn motion_trace_context(
    request: &SubmitJobRunRequest,
    transport_trace: Option<hebbian_contracts::TraceContext>,
) -> Option<hebbian_contracts::JobTraceContext> {
    let Some(transport_trace) = transport_trace else {
        return request.trace_context.clone();
    };
    let mut context = request
        .trace_context
        .clone()
        .unwrap_or(hebbian_contracts::JobTraceContext {
            task_id: None,
            turn_id: None,
            tool_call_id: None,
            trace: None,
        });
    context.trace.get_or_insert(transport_trace);
    Some(context)
}

struct PreparedJob {
    artifact: Arc<RetainedJobArtifact>,
    prior_job: Option<(String, Option<usize>)>,
}

fn prepare_submission(runtime: &JobRuntime, program: JobProgram) -> Result<PreparedJob, JobError> {
    let (source, prior_job) = match program {
        JobProgram::Interactive { .. } => return Err(JobError::IncompatibleCompilation),
        JobProgram::Source { job } => (job, None),
        JobProgram::Continue {
            prior_job_run_id,
            remaining,
        } => (remaining, Some((prior_job_run_id, None))),
        JobProgram::Compiled {
            compilation_id,
            continuation,
        } => {
            return Ok(PreparedJob {
                artifact: runtime.lookup_compilation(&compilation_id)?,
                prior_job: continuation.map(|lineage| {
                    (
                        lineage.prior_job_run_id,
                        Some(lineage.parent_attempted_steps),
                    )
                }),
            });
        }
    };
    match runtime.compile_source(source, CompilationRetention::InMemory)? {
        JobCompilation::Ready(artifact) => Ok(PreparedJob {
            artifact,
            prior_job,
        }),
        JobCompilation::Rejected(diagnostics) => Err(JobError::CompilationRejected(diagnostics)),
    }
}
