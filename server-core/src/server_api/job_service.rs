use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use hebbian_contracts::{JobCameraHistory, SnapshotName};

use crate::control_link::LinkHandle;

use super::{
    JobCameraSource, SHUTTING_DOWN,
    admission::AdmissionOwner,
    job_images::JobImages,
    runtime::{JobStart, StartedJob, run_compiled_job},
    submissions::JobSubmissionError,
};

pub(super) struct JobService {
    shutdown_requested: Arc<AtomicBool>,
    cameras: OnceLock<JobCameraSource>,
    images: JobImages,
}

impl JobService {
    pub(super) fn new(
        runtime: &tokio::runtime::Handle,
        shutdown_requested: Arc<AtomicBool>,
    ) -> Self {
        let images = JobImages::default();
        images.start_cleanup(runtime);
        Self {
            shutdown_requested,
            cameras: OnceLock::new(),
            images,
        }
    }

    pub(super) fn attach_cameras(&self, source: JobCameraSource) {
        let _ = self.cameras.set(source);
    }

    pub(super) async fn camera_history(&self, id: &str) -> Option<JobCameraHistory> {
        self.images.read(id).await
    }

    pub(super) fn check_accepting_jobs(&self) -> Result<(), JobSubmissionError> {
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(JobSubmissionError::Unavailable(SHUTTING_DOWN));
        }
        Ok(())
    }

    pub(super) async fn start_job(
        self: Arc<Self>,
        admission: &AdmissionOwner,
        links: BTreeMap<String, LinkHandle>,
        start: JobStart,
        capture_cameras: Vec<SnapshotName>,
        await_first_admission: bool,
    ) -> Result<(), JobSubmissionError> {
        let execution_admission = admission.clone();
        let submission_span = tracing::Span::current();
        // INVARIANT: Register the job and its observers before later admission decisions run.
        let (initialized, mut updates) = admission
            .decide(move |state| {
                self.check_accepting_jobs()?;
                if *start.cancellation.borrow() {
                    return Err(JobSubmissionError::Cancelled);
                }

                let operation_id = start.operation_id;
                let StartedJob {
                    progress,
                    initialized,
                } = submission_span
                    .in_scope(|| run_compiled_job(state, execution_admission, links, start))
                    .map_err(JobSubmissionError::ExecutionRefused)?;
                let updates = progress.subscribe();
                if !capture_cameras.is_empty() {
                    self.images.start(
                        operation_id.canonical_string(),
                        updates.clone(),
                        capture_cameras,
                        self.cameras.get().cloned(),
                    );
                }
                Ok((initialized, updates))
            })
            .await
            .map_err(|_| JobSubmissionError::Unavailable("Server admission is unavailable"))??;
        initialized
            .await
            .map_err(|_| JobSubmissionError::Unavailable("Job acceptance was not persisted"))?;
        if await_first_admission {
            updates
                .wait_for(|run| {
                    !run.steps.is_empty()
                        || !run.phase.is_active()
                        || matches!(run.phase, hebbian_contracts::JobRunPhase::Running { .. })
                })
                .await
                .map_err(|_| {
                    JobSubmissionError::Unavailable("First step admission is unavailable")
                })?;
        }
        Ok(())
    }
}
