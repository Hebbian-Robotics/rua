use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::StatusCode;
use hebbian_contracts::{
    CompilationDiagnostic, CompilationTarget, Job, RunEvent, ServerMessage, TraceSpan,
};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

use crate::control_link::LinkHandle;

use super::admission::AdmissionOwner;
use super::compiled_jobs::{
    ArtifactLookup, CompilationRetention, CompiledJobStore, JobCompilation, RetainedJobArtifact,
};
use super::events::{EventJournal, EventSubscription, ServerEvent, StreamPayload};
use super::submissions::{JobSubmissionError, LeaseRevocations, LeaseSubmissions};
use super::telemetry::RunTelemetry;

pub(super) type CameraInventorySource = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<dyn Future<Output = Option<Vec<hebbian_contracts::CameraListing>>> + Send>,
        > + Send
        + Sync,
>;

pub(super) const SHUTTING_DOWN: &str = "Server is shutting down";

pub(super) struct SnapshotSubscription {
    pub(super) sequence: u64,
    pub(super) items: Vec<Arc<StreamPayload>>,
    pub(super) updates: broadcast::Receiver<ServerEvent>,
}

pub(super) struct ServerHttpState {
    shutdown_requested: Arc<AtomicBool>,
    pub(super) job_cameras: OnceLock<super::JobCameraSource>,
    pub(super) camera_inventory: OnceLock<CameraInventorySource>,
    pub(super) job_history: Arc<OnceLock<super::job_history::JobHistory>>,
    pub(super) job_images: super::job_images::JobImages,
    compiled_jobs: CompiledJobStore,
    compilation_targets: OnceLock<Result<BTreeMap<String, CompilationTarget>, String>>,
    pub(super) trace_directories: Vec<PathBuf>,
    pub(super) trace_archive: OnceLock<recordings::TraceArchive>,
    arms: OnceLock<BTreeMap<String, LinkHandle>>,
    telemetry: Arc<dyn RunTelemetry>,
    run_changes: watch::Sender<()>,
    pub(super) admission: AdmissionOwner,
    pub(super) instance_id: String,
    pub(super) lease_submissions: LeaseSubmissions,
    pub(super) lease_revocations: LeaseRevocations,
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
        let job_images = super::job_images::JobImages::default();
        job_images.start_cleanup(runtime);
        Self {
            shutdown_requested,
            job_cameras: OnceLock::new(),
            camera_inventory: OnceLock::new(),
            job_history: Arc::new(OnceLock::new()),
            job_images,
            compiled_jobs: CompiledJobStore::default(),
            compilation_targets: OnceLock::new(),
            trace_directories,
            trace_archive: OnceLock::new(),
            arms: OnceLock::new(),
            telemetry,
            run_changes: watch::Sender::new(()),
            admission: AdmissionOwner::start(runtime, Arc::clone(&events)),
            instance_id: Uuid::new_v4().to_string(),
            lease_submissions: LeaseSubmissions::default(),
            lease_revocations: LeaseRevocations::default(),
            events,
        }
    }

    pub(super) async fn state_reflecting(
        &self,
        records: &[hebbian_contracts::ArmRecord],
    ) -> Option<u64> {
        self.events.state_reflecting(records).await
    }

    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutdown_requested.load(Ordering::Acquire)
    }

    pub(super) fn attach_arms(
        self: &Arc<Self>,
        arms: BTreeMap<String, LinkHandle>,
        runtime: Option<&tokio::runtime::Handle>,
    ) {
        if self.arms.set(arms.clone()).is_err() {
            return;
        }
        let Some(runtime) = runtime else { return };
        let snapshot_arms = arms.clone();
        let snapshot_state = Arc::clone(self);
        runtime.spawn(async move {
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
        });
        if let Some(lease_link) = arms.values().next().cloned() {
            let admission = self.admission.clone();
            runtime.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(100));
                loop {
                    interval.tick().await;
                    let lease_link = lease_link.clone();
                    if admission
                        .decide(move |_| lease_link.tick_lease())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
        for (arm_name, link) in arms {
            let arm_state = Arc::clone(self);
            let event_link = link.clone();
            runtime.spawn(async move {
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
            });
            runtime.spawn(crate::server_api::interlocks::watch_arm(
                link,
                self.admission.clone(),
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
        let arms = self
            .arms()
            .ok_or_else(|| anyhow::anyhow!("Robot arms are not ready"))?;
        let targets = self.compilation_targets().map_err(anyhow::Error::msg)?;
        if let Err(diagnostic) = crate::compiler::validate_job_step_limit(&source) {
            return Ok(JobCompilation::Rejected(diagnostic));
        }
        for (step_index, step) in source.steps.iter().enumerate() {
            let mut links = step
                .arms
                .keys()
                .filter_map(|arm| arms.get(arm).map(|link| (arm, link)));
            if let Some((first_arm, first_link)) = links.next() {
                for (arm, link) in links {
                    if let Err(error) =
                        first_link.require_controller_group([link.controller_group()])
                    {
                        return Ok(JobCompilation::Rejected(CompilationDiagnostic {
                            step: Some(step_index),
                            arm: Some(arm.clone()),
                            detail: format!("{} ({first_arm}, {arm})", error.detail),
                        }));
                    }
                }
            }
        }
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

    // INVARIANT: Every arm shares the server lease; any ready arm can handle lease operations.
    pub(super) fn lease_link(&self) -> Option<&LinkHandle> {
        self.arms().and_then(|arms| arms.values().next())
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

    pub(super) fn job_run_id(&self, reference: String) -> Result<String, (StatusCode, String)> {
        if let Some((instance, job_run_id)) = reference.split_once('~') {
            self.require_server_instance(instance)?;
            return Ok(job_run_id.to_owned());
        }
        Ok(reference)
    }

    pub(super) fn validate_submission_id(
        &self,
        server_instance_id: &str,
        request_id: &str,
    ) -> Result<Uuid, (StatusCode, String)> {
        self.require_server_instance(server_instance_id)?;
        let id = Uuid::parse_str(request_id).map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "Expected a UUID v4 request ID".to_owned(),
            )
        })?;
        if id.get_version_num() != 4 || id.get_variant() != uuid::Variant::RFC4122 {
            return Err((
                StatusCode::BAD_REQUEST,
                "Expected a UUID v4 request ID".to_owned(),
            ));
        }
        Ok(id)
    }
}
