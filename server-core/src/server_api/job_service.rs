use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::watch;

use hebbian_contracts::{JobCameraHistory, SnapshotName};

use crate::control_link::LinkHandle;

use super::{
    JobCameraSource, SHUTTING_DOWN,
    admission::AdmissionOwner,
    job_images::JobImages,
    runtime::{JobStart, StartedJob, run_compiled_job},
    submissions::JobSubmissionError,
};

const CAMERA_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const CAMERA_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct RunCameraChecks {
    unavailable: watch::Receiver<Option<SnapshotName>>,
    _monitor: tokio::task::JoinSet<()>,
}

impl RunCameraChecks {
    pub(super) async fn new(
        cameras: Vec<SnapshotName>,
        inventory: Option<super::http_state::CameraInventorySource>,
    ) -> Self {
        let mut monitor = tokio::task::JoinSet::new();
        let (reported, unavailable) = watch::channel(None);
        if let Some(first_camera) = cameras.first() {
            let first_camera = first_camera.clone();
            let probe = move || {
                let inventory = inventory.clone();
                let cameras = cameras.clone();
                let first_camera = first_camera.clone();
                async move {
                    let Some(inventory) = inventory else {
                        return Some(first_camera);
                    };
                    let Ok(Some(listed)) =
                        tokio::time::timeout(CAMERA_CHECK_TIMEOUT, inventory()).await
                    else {
                        return Some(first_camera);
                    };
                    cameras.into_iter().find(|camera| {
                        !listed
                            .iter()
                            .any(|entry| entry.name == camera.as_str() && entry.available)
                    })
                }
            };
            reported.send_replace(probe().await);
            if unavailable.borrow().is_none() {
                monitor.spawn(async move {
                    loop {
                        tokio::time::sleep(CAMERA_CHECK_INTERVAL).await;
                        if let Some(camera) = probe().await {
                            reported.send_replace(Some(camera));
                            break;
                        }
                    }
                });
            }
        }
        Self {
            unavailable,
            _monitor: monitor,
        }
    }

    pub(super) fn require(&self, step: usize) -> Result<(), hebbian_contracts::ExecutionFailure> {
        if let Some(camera) = self.unavailable.borrow().as_ref() {
            return Err(hebbian_contracts::ExecutionFailure::Authority {
                step,
                detail: format!("Required camera {camera} is unavailable"),
            });
        }
        Ok(())
    }
}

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
        let (first_admission, initialized) = admission
            .decide(move |state| {
                self.check_accepting_jobs()?;
                if *start.cancellation.borrow() {
                    return Err(JobSubmissionError::Cancelled);
                }

                let operation_id = start.operation_id;
                let StartedJob {
                    progress,
                    first_admission,
                    initialized,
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
                Ok((first_admission, initialized))
            })
            .await
            .map_err(|_| JobSubmissionError::Unavailable("Server admission is unavailable"))??;
        initialized
            .await
            .map_err(|_| JobSubmissionError::Unavailable("Job acceptance was not persisted"))?;
        if let Some(first_admission) = first_admission {
            // INVARIANT: The worker drops the notification after publishing a terminal failure.
            let _ = first_admission.await;
        }
        Ok(())
    }
}
