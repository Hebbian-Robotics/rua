use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use hebbian_contracts::{
    CompilationTarget, ExecutionTrace, Job, JobCameraHistory, JobRun, SnapshotName,
};

use super::{
    ExecutionRefusal, JobRuntime, RequestError, SHUTTING_DOWN,
    admission::AdmissionClosed,
    compiled_jobs::{ArtifactLookup, CompilationRetention, JobCompilation, RetainedJobArtifact},
    executor::{JobStart, StartedJob, run_compiled_job},
    submissions::OperationId,
};
use hebbian_rua_controller::control_link::LinkHandle;

#[derive(Clone, Debug)]
pub enum JobError {
    Request(RequestError),
    Unavailable(&'static str),
    SessionRequired(String),
    Cancelled,
    ConflictingRequest,
    Expired,
    NotRetained,
    PreviouslySubmitted,
    PreviouslyRejected(String),
    InvalidDemonstrationLabel,
    MissingPurpose,
    MissingCompilation,
    IncompatibleCompilation,
    ExecutionRefused(ExecutionRefusal),
    CompilationRejected(Vec<hebbian_contracts::CompilationDiagnostic>),
    HistoryUnavailable,
    Internal(String),
}

impl std::fmt::Display for JobError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(error) => error.fmt(formatter),
            Self::Unavailable(detail) => formatter.write_str(detail),
            Self::Cancelled => formatter.write_str("Operation was cancelled before admission"),
            Self::ConflictingRequest => {
                formatter.write_str("Request identifier already belongs to different work")
            }
            Self::Expired => formatter.write_str("Submission outcome expired"),
            Self::NotRetained => formatter.write_str("Job is not retained"),
            Self::PreviouslySubmitted => {
                formatter.write_str("This job ID was already submitted and will not execute again")
            }
            Self::SessionRequired(detail)
            | Self::PreviouslyRejected(detail)
            | Self::Internal(detail) => formatter.write_str(detail),
            Self::InvalidDemonstrationLabel => {
                formatter.write_str("A demonstration label must contain 1 to 200 characters")
            }
            Self::MissingPurpose => formatter.write_str("A job needs a purpose"),
            Self::MissingCompilation => formatter.write_str(
                "Compilation artifact is unknown or expired; compile the saved source again",
            ),
            Self::IncompatibleCompilation => formatter
                .write_str("Compilation configuration changed; compile the saved source again"),
            Self::ExecutionRefused(refusal) => refusal.fmt(formatter),
            Self::CompilationRejected(diagnostics) => {
                for (index, diagnostic) in diagnostics.iter().enumerate() {
                    if index > 0 {
                        writeln!(formatter)?;
                    }
                    diagnostic.fmt(formatter)?;
                }
                Ok(())
            }
            Self::HistoryUnavailable => formatter.write_str("Job history is unavailable"),
        }
    }
}

impl std::error::Error for JobError {}

impl From<AdmissionClosed> for JobError {
    fn from(_: AdmissionClosed) -> Self {
        Self::Unavailable("Server admission is unavailable")
    }
}

impl From<RequestError> for JobError {
    fn from(error: RequestError) -> Self {
        Self::Request(error)
    }
}

impl JobRuntime {
    pub fn compile_job(&self, source: Job) -> Result<JobCompilation, JobError> {
        self.compile_source(source, CompilationRetention::WithInspectionFiles)
    }

    pub(super) fn compile_source(
        &self,
        source: Job,
        retention: CompilationRetention,
    ) -> Result<JobCompilation, JobError> {
        let targets = self.compilation_targets()?;
        self.compiled_jobs
            .compile(&self.instance_id, targets, source, retention)
            .map_err(|error| JobError::Internal(format!("{error:#}")))
    }

    pub fn lookup_compilation(&self, id: &str) -> Result<Arc<RetainedJobArtifact>, JobError> {
        let targets = self.compilation_targets()?;
        match self.compiled_jobs.lookup(id, targets) {
            ArtifactLookup::Found(artifact) => Ok(artifact),
            ArtifactLookup::Missing => Err(JobError::MissingCompilation),
            ArtifactLookup::Incompatible => Err(JobError::IncompatibleCompilation),
        }
    }

    pub fn control_group_capabilities(
        &self,
    ) -> Result<BTreeMap<String, hebbian_contracts::RobotControlGroupCapabilities>, JobError> {
        use hebbian_contracts::RobotControlGroupCapabilities;
        let links = &self.assigned_control_groups()?.links;
        Ok(self
            .compilation_targets()?
            .iter()
            .map(|(control_group, target)| {
                let config = links[control_group].config();
                let (profile, description) = config.server_profile();
                (
                    control_group.clone(),
                    RobotControlGroupCapabilities {
                        profile,
                        description,
                        joint_names: config.server_joint_names().to_vec(),
                        joint_count: target.joint_count,
                        effort_unit: config.effort_unit(),
                        command_space: target
                            .command_space
                            .filter(|_| target.control_mode.supports_joint_moves()),
                        supports_joint_moves: target.command_space.is_none()
                            && target.control_mode.supports_joint_moves(),
                        supports_pose_moves: target.control_mode.supports_pose_moves(),
                        gripper_access: target.gripper_access(),
                    },
                )
            })
            .collect())
    }

    pub fn compilation_targets(&self) -> Result<&BTreeMap<String, CompilationTarget>, JobError> {
        let control_groups = &self.assigned_control_groups()?.links;
        self.compilation_targets
            .get_or_init(|| {
                super::compiled_jobs::server_targets(control_groups)
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|detail| JobError::Internal(detail.clone()))
    }

    pub async fn latest_job_run(&self) -> Result<Option<JobRun>, JobError> {
        Ok(self.admission.latest_job_run().await?)
    }

    pub async fn job_run(&self, id: &str) -> Result<Option<JobRun>, JobError> {
        self.find_job_run(OperationId::try_from(id)?.canonical_string())
            .await
    }

    async fn find_job_run(&self, id: String) -> Result<Option<JobRun>, JobError> {
        if let Some(run) = self.admission.find_job_run(id.clone()).await? {
            return Ok(Some(run));
        }
        self.saved_job_run(id).await
    }

    async fn saved_job_run(&self, id: String) -> Result<Option<JobRun>, JobError> {
        let Some(history) = self.history() else {
            return Ok(None);
        };
        history
            .inspect_run(id, self.instance_id.clone())
            .await
            .map_err(|error| {
                tracing::error!(%error, "Cannot read job history");
                JobError::HistoryUnavailable
            })
    }

    pub(super) async fn find_prior_job(&self, id: String) -> Result<JobRun, JobError> {
        self.find_job_run(id)
            .await?
            .ok_or(JobError::ExecutionRefused(ExecutionRefusal::PriorUnknown))
    }

    pub async fn execution_trace(&self, id: String) -> Result<Option<ExecutionTrace>, JobError> {
        let Some(history) = self.history() else {
            return Ok(None);
        };
        history
            .execution_trace(id, self.instance_id.clone())
            .await
            .map_err(|error| {
                tracing::error!(%error, "Cannot read saved job");
                JobError::HistoryUnavailable
            })
    }

    pub async fn camera_history(&self, id: &str) -> Option<JobCameraHistory> {
        self.images.read(id).await
    }

    pub async fn wait_job_run_completion(
        &self,
        id: &str,
        timeout: Duration,
    ) -> Result<Option<JobRun>, JobError> {
        let operation = OperationId::try_from(id)?;
        let Some(mut progress) = self.admission.subscribe_job_completion(operation).await? else {
            let run = self
                .saved_job_run(operation.canonical_string())
                .await?
                .ok_or(JobError::NotRetained)?;
            return Ok((!run.phase.is_active()).then_some(run));
        };
        match tokio::time::timeout(timeout, progress.wait_for(|run| !run.phase.is_active())).await {
            Ok(Ok(record)) => Ok(Some(record.clone())),
            Ok(Err(_)) => Err(JobError::Unavailable("Job progress is unavailable")),
            Err(_) => Ok(None),
        }
    }

    pub async fn cancel_job_run(&self, id: &str) -> Result<bool, JobError> {
        Ok(self
            .admission
            .cancel_job_run(OperationId::try_from(id)?)
            .await?)
    }

    pub(super) fn check_accepting_jobs(&self) -> Result<(), JobError> {
        if self.is_shutting_down() {
            return Err(JobError::Unavailable(SHUTTING_DOWN));
        }
        Ok(())
    }

    pub(super) async fn start_job(
        self: &Arc<Self>,
        links: BTreeMap<String, LinkHandle>,
        start: JobStart,
        capture_cameras: Vec<SnapshotName>,
        await_first_admission: bool,
    ) -> Result<(), JobError> {
        let runtime = Arc::clone(self);
        let submission_span = tracing::Span::current();
        // INVARIANT: Register the job and its observers before later admission decisions run.
        let (initialized, mut updates) = self
            .admission
            .decide(move |state| {
                runtime.check_accepting_jobs()?;
                if *start.cancellation.borrow() {
                    return Err(JobError::Cancelled);
                }

                let operation_id = start.operation_id;
                let StartedJob {
                    progress,
                    initialized,
                } = submission_span
                    .in_scope(|| run_compiled_job(state, runtime.admission.clone(), links, start))
                    .map_err(JobError::ExecutionRefused)?;
                let updates = progress.subscribe();
                if !capture_cameras.is_empty() {
                    runtime.images.start(
                        operation_id.canonical_string(),
                        updates.clone(),
                        capture_cameras,
                        runtime.cameras.get().cloned(),
                    );
                }
                Ok((initialized, updates))
            })
            .await??;
        initialized
            .await
            .map_err(|_| JobError::Unavailable("Job acceptance was not persisted"))?;
        if await_first_admission {
            updates
                .wait_for(|run| {
                    !run.steps.is_empty()
                        || !run.phase.is_active()
                        || matches!(run.phase, hebbian_contracts::JobRunPhase::Running { .. })
                })
                .await
                .map_err(|_| JobError::Unavailable("First step admission is unavailable"))?;
        }
        Ok(())
    }
}
