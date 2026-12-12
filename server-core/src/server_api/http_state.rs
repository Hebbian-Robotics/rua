use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::StatusCode;
use hebbian_contracts::{CompilationTarget, Job, RunEvent, ServerMessage, TraceSpan};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::control_link::LinkHandle;

use super::admission::AdmissionOwner;
use super::compiled_jobs::{
    ArtifactLookup, CompilationRetention, CompiledJobStore, JobCompilation, RetainedJobArtifact,
};
use super::events::{EventJournal, EventSubscription, ServerEvent, StreamPayload};
use super::job_service::JobService;
use super::required_cameras::CameraInventorySource;
use super::submissions::JobSubmissionError;
use super::telemetry::RunTelemetry;

pub(super) struct SnapshotSubscription {
    pub(super) sequence: u64,
    pub(super) items: Vec<Arc<StreamPayload>>,
    pub(super) updates: broadcast::Receiver<ServerEvent>,
}

pub(super) struct ServerHttpState {
    shutdown_requested: Arc<AtomicBool>,
    pub(super) retired: CancellationToken,
    pub(super) live_streams: CancellationToken,
    pub(super) current_assignment: OnceLock<super::AssignmentCheck>,
    pub(super) jobs: Arc<JobService>,
    pub(super) camera_inventory: OnceLock<CameraInventorySource>,
    pub(super) agent_task_observer: Arc<OnceLock<super::history_http::AgentTaskObserver>>,
    pub(super) job_history: Arc<OnceLock<super::job_history::JobHistory>>,
    compiled_jobs: CompiledJobStore,
    compilation_targets: OnceLock<Result<BTreeMap<String, CompilationTarget>, String>>,
    pub(super) trace_directories: Vec<PathBuf>,
    pub(super) trace_archive: OnceLock<recordings::TraceArchive>,
    arms: OnceLock<BTreeMap<String, LinkHandle>>,
    motion_authority: OnceLock<Arc<crate::motion_authority::MotionAuthority>>,
    telemetry: Arc<dyn RunTelemetry>,
    run_changes: watch::Sender<()>,
    pub(super) admission: AdmissionOwner,
    pub(super) control_ids: Arc<super::submissions::ControlIdLedger>,
    pub(super) instance_id: String,
    events: Arc<EventJournal>,
}

impl ServerHttpState {
    pub(super) fn new(
        runtime: &tokio::runtime::Handle,
        shutdown_requested: Arc<AtomicBool>,
        trace_directories: Vec<PathBuf>,
        telemetry: Arc<dyn RunTelemetry>,
    ) -> Self {
        let events = Arc::new(EventJournal::default());
        let jobs = Arc::new(JobService::new(runtime, Arc::clone(&shutdown_requested)));
        let retired = CancellationToken::new();
        Self {
            shutdown_requested,
            live_streams: retired.child_token(),
            retired,
            current_assignment: OnceLock::new(),
            jobs,
            camera_inventory: OnceLock::new(),
            agent_task_observer: Arc::new(OnceLock::new()),
            job_history: Arc::new(OnceLock::new()),
            compiled_jobs: CompiledJobStore::default(),
            compilation_targets: OnceLock::new(),
            trace_directories,
            trace_archive: OnceLock::new(),
            arms: OnceLock::new(),
            motion_authority: OnceLock::new(),
            telemetry,
            run_changes: watch::Sender::new(()),
            admission: AdmissionOwner::start(runtime, Arc::clone(&events)),
            control_ids: Arc::default(),
            instance_id: Uuid::new_v4().to_string(),
            events,
        }
    }

    pub(super) async fn state_reflecting(
        &self,
        records: &[hebbian_contracts::ArmRecord],
    ) -> Option<u64> {
        self.events.state_reflecting(records).await
    }

    pub(super) fn motion_authority(&self) -> Option<Arc<crate::motion_authority::MotionAuthority>> {
        self.motion_authority.get().cloned()
    }

    pub(super) fn is_shutting_down(&self) -> bool {
        self.retired.is_cancelled() || self.shutdown_requested.load(Ordering::Acquire)
    }

    pub(super) async fn ensure_current_assignment(&self) -> Result<(), &'static str> {
        if let Some(check) = self.current_assignment.get() {
            super::confirm_assignment(check).await?;
        }
        Ok(())
    }

    pub(super) async fn ensure_assignment_ready(&self) -> Result<(), &'static str> {
        use crate::control_link::MAX_LIVE_FEEDBACK_AGE;
        if self.current_assignment.get().is_none() {
            return Ok(());
        }
        self.ensure_current_assignment().await?;
        let unavailable = "Waiting for fresh feedback from the assigned controller";
        let Some(arms) = self.arms().filter(|arms| !arms.is_empty()) else {
            return Err(unavailable);
        };
        let deadline = tokio::time::Instant::now() + MAX_LIVE_FEEDBACK_AGE;
        for arm in arms.values() {
            let Some(view) = tokio::time::timeout_at(deadline, arm.view())
                .await
                .ok()
                .flatten()
            else {
                return Err(unavailable);
            };
            if view
                .sample_age
                .is_none_or(|age| age > MAX_LIVE_FEEDBACK_AGE)
            {
                return Err(unavailable);
            }
            match view.sample.map(|sample| sample.mode) {
                Some(hebbian_contracts::ArmMode::Faulted) => {
                    return Err("Resolve the controller fault before starting new work");
                }
                None | Some(hebbian_contracts::ArmMode::Disconnected) => return Err(unavailable),
                Some(_) => {}
            }
        }
        Ok(())
    }

    pub(super) fn attach_arms(
        self: &Arc<Self>,
        arms: BTreeMap<String, LinkHandle>,
        motion_authority: Arc<crate::motion_authority::MotionAuthority>,
        runtime: Option<&tokio::runtime::Handle>,
    ) {
        if self.motion_authority.set(motion_authority).is_err()
            || self.arms.set(arms.clone()).is_err()
        {
            return;
        }
        let Some(runtime) = runtime else { return };
        let snapshot_arms = arms.clone();
        let snapshot_state = Arc::clone(self);
        runtime.spawn(self.retired.clone().run_until_cancelled_owned(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            loop {
                interval.tick().await;
                if let Ok(Some(state)) = tokio::time::timeout(
                    Duration::from_secs(3),
                    crate::server_api::state::server_state(&snapshot_arms),
                )
                .await
                {
                    snapshot_state.publish_event(ServerMessage::State {
                        state: Box::new(state),
                    });
                } else {
                    snapshot_state.invalidate_server_state();
                }
            }
        }));
        for (arm_name, link) in arms {
            let arm_state = Arc::clone(self);
            let event_link = link.clone();
            runtime.spawn(self.retired.clone().run_until_cancelled_owned(async move {
                loop {
                    let (client, mut frames) = event_link.connect(4096);
                    event_link.snapshot(client);
                    while let Some(frame) = frames.recv().await {
                        arm_state.publish_event(ServerMessage::Frame {
                            arm: arm_name.clone(),
                            frame: Box::new(frame),
                        });
                    }
                    event_link.disconnect(client);
                    arm_state.resync_arm(arm_name.clone());
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }));
            runtime.spawn(self.retired.clone().run_until_cancelled_owned(
                crate::server_api::interlocks::watch_arm(link, self.admission.clone()),
            ));
        }
    }

    pub(super) fn publish_event(&self, message: ServerMessage) {
        self.events.publish(message);
    }

    pub(super) fn invalidate_server_state(&self) {
        self.events.invalidate_server_state();
    }

    pub(super) fn resync_arm(&self, arm: String) {
        self.events.resync_arm(arm);
    }

    pub(super) fn subscribe_with_snapshot(&self) -> Option<SnapshotSubscription> {
        let (sequence, items, updates) = self.events.subscribe_with_snapshot();
        if !items.iter().any(|event| event.is_server_state()) {
            return None;
        }
        Some(SnapshotSubscription {
            sequence,
            items,
            updates,
        })
    }

    pub(super) fn subscribe_after(&self, sequence: u64) -> EventSubscription {
        self.events.subscribe_after(sequence)
    }

    pub(super) fn record_run_event(&self, event: RunEvent) {
        self.telemetry.record_event(event);
        self.run_changes.send_replace(());
    }

    pub(super) fn record_run_spans(&self, spans: Vec<TraceSpan>) {
        self.telemetry.record_spans(spans);
        self.run_changes.send_replace(());
    }

    pub(super) fn subscribe_run(&self) -> watch::Receiver<()> {
        self.run_changes.subscribe()
    }

    pub(super) fn run_replay_window(&self) -> super::RunReplayWindow {
        self.telemetry.replay_window()
    }

    pub(super) fn run_updates(
        &self,
        sequence: &mut u64,
        revision: &mut Option<u64>,
    ) -> super::telemetry::RunUpdates {
        self.telemetry.updates(sequence, revision)
    }

    pub(super) fn arms(&self) -> Option<&BTreeMap<String, LinkHandle>> {
        self.arms.get()
    }

    pub(super) fn compile_job(
        &self,
        source: Job,
        retention: CompilationRetention,
    ) -> anyhow::Result<JobCompilation> {
        let targets = self.compilation_targets().map_err(anyhow::Error::msg)?;
        self.compiled_jobs
            .compile(&self.instance_id, targets, source, retention)
    }

    pub(super) fn lookup_compilation(
        &self,
        id: &str,
    ) -> Result<Arc<RetainedJobArtifact>, JobSubmissionError> {
        let targets = self
            .compilation_targets()
            .map_err(JobSubmissionError::Internal)?;
        match self.compiled_jobs.lookup(id, targets) {
            ArtifactLookup::Found(artifact) => Ok(artifact),
            ArtifactLookup::Missing => Err(JobSubmissionError::MissingCompilation),
            ArtifactLookup::Incompatible => Err(JobSubmissionError::IncompatibleCompilation),
        }
    }

    pub(super) fn compilation_targets(
        &self,
    ) -> Result<&BTreeMap<String, CompilationTarget>, String> {
        let arms = self.arms().ok_or("Robot arms are not ready")?;
        self.compilation_targets
            .get_or_init(|| {
                super::compiled_jobs::server_targets(arms).map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    pub(super) fn require_server_instance(
        &self,
        server_instance_id: &str,
    ) -> Result<(), (StatusCode, String)> {
        if server_instance_id != self.instance_id {
            return Err((
                StatusCode::CONFLICT,
                "Server instance changed; request outcome is unknown".to_owned(),
            ));
        }
        Ok(())
    }
}
