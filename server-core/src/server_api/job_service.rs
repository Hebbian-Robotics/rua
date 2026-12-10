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
    ) -> Result<(), JobSubmissionError> {
        let execution_admission = admission.clone();
        // INVARIANT: Register the job and its observers before later admission decisions run.
        let first_admission = admission
            .decide(move |state| {
                self.check_accepting_jobs()?;
                if *start.cancellation.borrow() {
                    return Err(JobSubmissionError::Cancelled);
                }

                let operation_id = start.operation_id;
                let StartedJob {
                    progress,
                    first_admission,
                } = run_compiled_job(execution_admission, &mut state.executions, &links, start)
                    .map_err(JobSubmissionError::ExecutionRefused)?;
                state.operations.track_job(operation_id, &progress);
                let updates = progress.subscribe();
                state.publish_execution(updates.borrow().clone());
                if !capture_cameras.is_empty() {
                    self.images.start(
                        operation_id.canonical_string(),
                        updates,
                        capture_cameras,
                        self.cameras.get().cloned(),
                    );
                }
                Ok(first_admission)
            })
            .await
            .map_err(|_| JobSubmissionError::Unavailable("Server admission is unavailable"))??;
        if let Some(first_admission) = first_admission {
            // INVARIANT: The worker drops the notification after publishing a terminal failure.
            let _ = first_admission.await;
        }
        Ok(())
    }
}
