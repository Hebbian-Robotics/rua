use std::sync::Arc;

use hebbian_contracts::{JobRun, OperationStatus, ServerMessage};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    events::EventJournal,
    executions::ExecutionRegistry,
    submissions::{OperationId, Operations, TerminalMotion},
};

pub(super) struct AdmissionState {
    executions: ExecutionRegistry,
    operations: Operations,
    events: Arc<EventJournal>,
}

impl AdmissionState {
    pub(super) fn start_job(
        &mut self,
        owner: AdmissionOwner,
        links: &std::collections::BTreeMap<String, crate::control_link::LinkHandle>,
        start: super::runtime::JobStart,
    ) -> Result<super::runtime::StartedJob, super::executions::ExecutionRefusal> {
        let operation_id = start.operation_id;
        let started = super::runtime::run_compiled_job(owner, &mut self.executions, links, start)?;
        self.operations.track_job(operation_id, &started.progress);
        self.publish_execution(started.progress.subscribe().borrow().clone());
        Ok(started)
    }

    fn publish_execution(&self, record: JobRun) {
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

    pub(super) async fn with_operations<T: Send + 'static>(
        &self,
        apply: impl FnOnce(&mut Operations) -> T + Send + 'static,
    ) -> Result<T, AdmissionClosed> {
        self.decide(move |state| apply(&mut state.operations)).await
    }

    pub(super) async fn begin_stopping(
        &self,
        progress: super::executions::ExecutionProgress,
        step: usize,
    ) -> Result<Option<JobRun>, AdmissionClosed> {
        self.decide(move |state| {
            let mut checkpoint = progress.subscribe().borrow().clone();
            if !checkpoint.phase.is_active() {
                return None;
            }
            checkpoint.phase = hebbian_contracts::JobRunPhase::Stopping { step };
            progress.update(|snapshot| *snapshot = checkpoint.clone());
            state.publish_execution(checkpoint.clone());
            Some(checkpoint)
        })
        .await
    }

    pub(super) async fn finalize_run(
        &self,
        progress: super::executions::ExecutionProgress,
        checkpoint: JobRun,
        motion_authority: Arc<crate::motion_authority::MotionAuthority>,
        reservation: Arc<[crate::motion_authority::GenerationTicket]>,
    ) -> Result<(), AdmissionClosed> {
        self.decide(move |state| {
            if progress.subscribe().borrow().phase.is_active() {
                motion_authority.release_run(&reservation);
                progress.update(|snapshot| *snapshot = checkpoint.clone());
                state.publish_execution(checkpoint);
            }
        })
        .await
    }

    pub(super) async fn publish_run_checkpoint(
        &self,
        progress: super::executions::ExecutionProgress,
        checkpoint: JobRun,
    ) -> Result<(), AdmissionClosed> {
        self.decide(move |state| {
            progress.update(|record| *record = checkpoint.clone());
            state.publish_execution(checkpoint);
        })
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

    pub(super) async fn cancel_job_run(&self, id: OperationId) -> Result<bool, AdmissionClosed> {
        self.decide(move |state| state.operations.cancel_job(id))
            .await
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

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_contracts::{
        Job, JobProgram, JobRunPhase, JobSubmissionRecord, RecordedJobRequest,
    };

    #[tokio::test]
    async fn continuation_finds_a_parent_evicted_from_the_live_registry() {
        let server = super::super::http_state::ServerHttpState::new(
            &tokio::runtime::Handle::current(),
            Arc::default(),
            vec![],
            Arc::new(super::super::telemetry::DiscardTelemetry),
        );
        let directory = tempfile::tempdir().unwrap();
        let history = super::super::job_history::JobHistory::open(
            &directory.path().join("history.sqlite3"),
            || None,
        )
        .unwrap();
        let parent_id = uuid::Uuid::new_v4().to_string();
        let parent = JobRun {
            id: parent_id.clone(),
            continuation: None,
            compilation_id: "compilation".into(),
            arms: vec!["arm".into()],
            requested_steps: vec![],
            phase: JobRunPhase::Completed,
            steps: vec![],
        };
        assert!(
            history
                .reserve(
                    OperationId::parse(&parent_id).unwrap(),
                    server.instance_id.clone(),
                    JobSubmissionRecord {
                        request_fingerprint: None,
                        purpose: Some("Parent job".into()),
                        request: RecordedJobRequest {
                            program: JobProgram::Source {
                                job: Job { steps: vec![] }
                            },
                            expected_revisions: std::collections::BTreeMap::new(),
                            await_first_admission: false,
                            capture_cameras: vec![],
                            required_cameras: vec![],
                        },
                        operator: None,
                        demonstration_label: None,
                        trace_context: None,
                    },
                )
                .await
                .unwrap()
        );
        history.append_run(parent.clone()).await.unwrap();
        assert!(server.job_history.set(history).is_ok());
        let retained_parent = parent.clone();
        server
            .admission
            .decide(move |state| {
                use super::super::executions::ActiveExecution;
                state
                    .executions
                    .install(ActiveExecution::new(retained_parent.clone()));
                for index in 0..100 {
                    let mut recent = retained_parent.clone();
                    recent.id = index.to_string();
                    state.executions.install(ActiveExecution::new(recent));
                }
            })
            .await
            .unwrap();
        assert!(
            server
                .admission
                .find_job_run(parent_id.clone())
                .await
                .unwrap()
                .is_none()
        );
        let recovered = super::super::job_http::find_prior_job(&server, parent_id).await;
        assert!(matches!(recovered, Ok(ref run) if *run == parent));
    }
}
