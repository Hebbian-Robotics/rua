use std::collections::BTreeMap;
use std::sync::Arc;

use hebbian_contracts::{JobRun, LeaseCameraReport, OperationStatus, ServerMessage, SnapshotName};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{control_link::LinkHandle, lease::CameraReportRefusal};

use super::{
    events::EventJournal,
    executions::ExecutionRegistry,
    http_state::{SHUTTING_DOWN, ServerHttpState},
    runtime::{JobStart, StartedJob, run_compiled_job},
    submissions::{JobSubmissionError, OperationId, Operations, TerminalMotion},
};

pub(super) struct AdmissionState {
    pub executions: ExecutionRegistry,
    pub operations: Operations,
    pub clock: fn() -> std::time::Instant,
    events: Arc<EventJournal>,
}

impl AdmissionState {
    pub fn publish_execution(&self, record: JobRun) {
        self.events.publish(ServerMessage::JobRunState {
            job_run: Some(record),
        });
    }
}

type Decision = Box<dyn FnOnce(&mut AdmissionState) + Send>;

#[derive(Clone)]
pub(super) struct AdmissionOwner {
    decisions: mpsc::Sender<Decision>,
}

#[derive(Debug)]
pub(super) struct AdmissionClosed;

impl AdmissionOwner {
    pub fn start(runtime: &tokio::runtime::Handle, events: Arc<EventJournal>) -> Self {
        let (decisions, mut pending) = mpsc::channel::<Decision>(64);
        runtime.spawn(async move {
            let mut state = AdmissionState {
                executions: ExecutionRegistry::default(),
                operations: Operations::default(),
                clock: std::time::Instant::now,
                events,
            };
            while let Some(decide) = pending.recv().await {
                decide(&mut state);
            }
        });
        Self { decisions }
    }

    pub async fn latest_job_run(&self) -> Result<Option<JobRun>, AdmissionClosed> {
        self.decide(|state| {
            state
                .executions
                .current()
                .map(|receiver| receiver.borrow().clone())
        })
        .await
    }

    pub async fn find_job_run(&self, id: String) -> Result<Option<JobRun>, AdmissionClosed> {
        self.decide(move |state| state.executions.lookup(&id)).await
    }

    pub async fn subscribe_job_completion(
        &self,
        id: Option<OperationId>,
    ) -> Result<Option<watch::Receiver<JobRun>>, AdmissionClosed> {
        self.decide(move |state| id.and_then(|id| state.operations.job_completion(id)))
            .await
    }

    pub async fn operation_status(
        &self,
        id: OperationId,
    ) -> Result<Option<OperationStatus>, AdmissionClosed> {
        self.decide(move |state| state.operations.status(id)).await
    }

    // INVARIANT: The caller starts its completion timeout after admission has accepted the read.
    pub async fn operation_completion(
        &self,
        id: OperationId,
    ) -> Result<impl Future<Output = Option<TerminalMotion>> + use<>, AdmissionClosed> {
        let operations = self.decide(|state| state.operations.clone()).await?;
        Ok(async move { operations.wait_for_completion(id).await })
    }

    pub async fn cancel_job_run(&self, id: String) -> Result<bool, AdmissionClosed> {
        self.decide(move |state| state.executions.cancel(&id)).await
    }

    pub async fn report_lease_camera(
        &self,
        link: LinkHandle,
        report: LeaseCameraReport,
    ) -> Result<Result<(), CameraReportRefusal>, AdmissionClosed> {
        self.decide(move |_| {
            link.report_camera(
                &report.lease_token,
                report.camera.as_str(),
                report.available,
            )
        })
        .await
    }

    pub async fn renew_lease(
        &self,
        link: LinkHandle,
        lease_token: String,
    ) -> Result<bool, AdmissionClosed> {
        self.decide(move |_| link.retain_lease(&lease_token)).await
    }

    // CONSTRAINT: A decision may enqueue controller work, but must return
    // without waiting for controller feedback, planning, or filesystem I/O.
    pub async fn decide<T: Send + 'static>(
        &self,
        decide: impl FnOnce(&mut AdmissionState) -> T + Send + 'static,
    ) -> Result<T, AdmissionClosed> {
        let (reply, result) = oneshot::channel();
        self.decisions
            .send(Box::new(move |state| {
                let _ = reply.send(decide(state));
            }))
            .await
            .map_err(|_| AdmissionClosed)?;
        result.await.map_err(|_| AdmissionClosed)
    }
}

impl ServerHttpState {
    pub(super) fn check_job_admission(&self) -> Result<(), JobSubmissionError> {
        if self.is_shutting_down() {
            return Err(JobSubmissionError::Unavailable(SHUTTING_DOWN));
        }
        Ok(())
    }

    pub(super) async fn admit_job(
        self: Arc<Self>,
        links: BTreeMap<String, LinkHandle>,
        start: JobStart,
        capture_cameras: Vec<SnapshotName>,
    ) -> Result<Option<oneshot::Receiver<()>>, JobSubmissionError> {
        let owner = self.admission.clone();
        self.admission
            .clone()
            .decide(move |state| {
                self.check_job_admission()?;
                if *start.cancellation.borrow() {
                    return Err(JobSubmissionError::Cancelled);
                }

                let operation_id = start.operation_id;
                let StartedJob {
                    progress,
                    first_admission,
                } = run_compiled_job(owner, &mut state.executions, &links, start)
                    .map_err(JobSubmissionError::ExecutionRefused)?;
                state.operations.track_job(operation_id, &progress);
                let updates = progress.subscribe();
                state.publish_execution(updates.borrow().clone());
                if !capture_cameras.is_empty() {
                    self.job_images.start(
                        operation_id.canonical_string(),
                        updates,
                        capture_cameras,
                        self.job_cameras.get().cloned(),
                    );
                }
                Ok(first_admission)
            })
            .await
            .map_err(|_| JobSubmissionError::Unavailable("Server admission is unavailable"))?
    }
}
