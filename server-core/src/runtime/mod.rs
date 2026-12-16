mod admission;
mod artifact_workspace;
mod command_service;
mod compiled_jobs;
mod disable;
mod events;
mod execution_registry;
mod executor;
mod history;
mod interlocks;
mod job_images;
mod jobs;
mod previews;
mod required_cameras;
mod session;
mod state;
mod step_preparation;
mod submissions;
mod submit;
pub use submit::SessionAuthorization;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hebbian_contracts::{CompilationTarget, ServerMessage};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use admission::AdmissionOwner;
use compiled_jobs::CompiledJobStore;
use events::EventJournal;
use hebbian_rua_controller::control_link::LinkHandle;
use hebbian_rua_controller::motion_authority::MotionAuthority;
use job_images::JobImages;
use submissions::ControlIdLedger;

pub use command_service::CommandError;
pub use compiled_jobs::{JobCompilation, RetainedJobArtifact};
pub use events::{EventSubscription, ServerEvent, StreamNotice, StreamPayload};
pub use execution_registry::ExecutionRefusal;
pub use history::{AgentEventReceipt, HistorySources, JobHistory};
pub use job_images::JobCameraSource;
pub use jobs::JobError;
pub use previews::PosePreviewBatchError;
pub use required_cameras::CameraInventorySource;
pub use session::{
    CONNECTION_REQUIRED, ClientAccount, ClientConnection, ClientIdentity, RobotSessions,
    SessionOrigin, SessionRecord,
};
pub use state::{arm_state, server_state};
pub use submissions::{CommandOutcomeUnknown, RequestError};

/// Transport details of one submission. They are not part of the request, so a
/// retry from another connection still matches the original.
#[derive(Clone, Debug, Default)]
pub struct SubmissionContext {
    pub trace: Option<hebbian_contracts::TraceContext>,
    pub authority: WorkAuthority,
}

/// What lets new work start.
#[derive(Clone, Debug)]
pub enum WorkAuthority {
    /// A client, which must be connected.
    Client(Option<hebbian_contracts::ConnectionId>),
    // ROBOT-SAFETY: Disabling an arm never needs a session, so neither does the
    // return home that comes first.
    ReturnHome,
}

impl Default for WorkAuthority {
    fn default() -> Self {
        Self::Client(None)
    }
}

pub type AssignmentCheck = Arc<dyn Fn() -> Result<(), &'static str> + Send + Sync>;

// WHY: The assignment authority may live in a database with its own blocking
// runtime. Leave async workers available for feedback, stops and shutdown.
pub async fn confirm_assignment(check: &AssignmentCheck) -> Result<(), &'static str> {
    let check = std::sync::Arc::clone(check);
    tokio::task::spawn_blocking(move || check())
        .await
        .map_err(|_| "Cannot confirm the controller configuration")?
}

pub(crate) const SHUTTING_DOWN: &str = "Server is shutting down";

pub struct SnapshotSubscription {
    pub sequence: u64,
    pub items: Vec<Arc<StreamPayload>>,
    pub updates: broadcast::Receiver<ServerEvent>,
}

struct ArmAssignment {
    links: BTreeMap<String, LinkHandle>,
    authority: Arc<MotionAuthority>,
}

pub struct JobRuntime {
    tasks: tokio::runtime::Handle,
    shutdown_requested: Arc<AtomicBool>,
    retired: CancellationToken,
    assignment_invalidated: CancellationToken,
    current_assignment: OnceLock<AssignmentCheck>,
    sessions: OnceLock<RobotSessions>,
    assignment: OnceLock<ArmAssignment>,
    camera_inventory: OnceLock<CameraInventorySource>,
    cameras: OnceLock<JobCameraSource>,
    images: JobImages,
    job_history: OnceLock<JobHistory>,
    compiled_jobs: CompiledJobStore,
    compilation_targets: OnceLock<Result<BTreeMap<String, CompilationTarget>, String>>,
    admission: AdmissionOwner,
    control_ids: Arc<ControlIdLedger>,
    instance_id: String,
    events: Arc<EventJournal>,
}

impl JobRuntime {
    #[must_use]
    pub fn new(tasks: &tokio::runtime::Handle, shutdown_requested: Arc<AtomicBool>) -> Arc<Self> {
        let events = Arc::new(EventJournal::default());
        let images = JobImages::default();
        images.start_cleanup(tasks);
        let retired = CancellationToken::new();
        Arc::new(Self {
            tasks: tasks.clone(),
            shutdown_requested,
            assignment_invalidated: retired.child_token(),
            retired,
            current_assignment: OnceLock::new(),
            sessions: OnceLock::new(),
            assignment: OnceLock::new(),
            camera_inventory: OnceLock::new(),
            cameras: OnceLock::new(),
            images,
            job_history: OnceLock::new(),
            compiled_jobs: CompiledJobStore::default(),
            compilation_targets: OnceLock::new(),
            admission: AdmissionOwner::start(tasks, Arc::clone(&events)),
            control_ids: Arc::default(),
            instance_id: Uuid::new_v4().to_string(),
            events,
        })
    }

    /// Run a task that belongs to this installation, and drop it when the
    /// installation is replaced.
    // INVARIANT: No task outlives the installation, so its history is released.
    pub fn spawn_until_retired(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.tasks
            .spawn(self.retired.clone().run_until_cancelled_owned(task));
    }

    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn require_live_assignment(&self, check: AssignmentCheck) {
        let _ = self.current_assignment.set(check);
    }

    /// Admit new work only from clients connected to these sessions.
    pub fn require_session(&self, sessions: RobotSessions) {
        let _ = self.sessions.set(sessions);
    }

    fn ensure_connected(&self, context: &SubmissionContext) -> Result<(), &'static str> {
        match (self.sessions.get(), &context.authority) {
            (Some(sessions), WorkAuthority::Client(connection_id)) => {
                sessions.require_connection(connection_id.as_ref())
            }
            (None, _) | (_, WorkAuthority::ReturnHome) => Ok(()),
        }
    }

    /// Wait until every command and job accepted before this call has finished.
    pub async fn wait_for_accepted_work(&self) {
        while !self.is_shutting_down() && !self.ready_for_maintenance().await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub fn retire(&self) {
        self.retired.cancel();
    }

    #[must_use]
    pub fn stream_cancellation(&self) -> CancellationToken {
        self.assignment_invalidated.child_token()
    }

    // ROBOT-SAFETY: Invalidate queued and running work if a different authority
    // supersedes this assignment. Keep feedback and explicit disable available.
    pub fn invalidate_assignment(&self) {
        self.assignment_invalidated.cancel();
        if let Some(arms) = self.arms() {
            for (arm, link) in arms {
                if let Err(error) = link.interrupt(None) {
                    tracing::warn!(%arm, detail = %error.detail, "Cannot queue stop on superseded controller");
                }
            }
        }
    }

    // INVARIANT: Check behind queued admission decisions while the caller excludes new requests.
    pub async fn ready_for_maintenance(&self) -> bool {
        self.admission
            .with_operations(|operations| !operations.has_unfinished_work())
            .await
            .unwrap_or(false)
            && self
                .assignment
                .get()
                .is_some_and(|assignment| !assignment.authority.has_reservations())
    }

    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.retired.is_cancelled() || self.shutdown_requested.load(Ordering::Acquire)
    }

    async fn ensure_current_assignment(&self) -> Result<(), &'static str> {
        if let Some(check) = self.current_assignment.get()
            && !self.assignment_invalidated.is_cancelled()
        {
            confirm_assignment(check).await?;
        }
        // ROBOT-SAFETY: Local invalidation is final, even without a backing
        // configuration store or if its last read completed after replacement.
        if self.assignment_invalidated.is_cancelled() {
            return Err("Waiting for the current controller configuration");
        }
        Ok(())
    }

    /// Whether the current assignment can accept a new session.
    pub async fn confirm_assignment_for_session(&self) -> Result<(), &'static str> {
        if self.is_shutting_down() {
            return Err(SHUTTING_DOWN);
        }
        self.ensure_current_assignment().await
    }

    async fn ensure_assignment_ready(&self) -> Result<(), &'static str> {
        use hebbian_contracts::MAX_LIVE_FEEDBACK_AGE;
        self.ensure_current_assignment().await?;
        if self.current_assignment.get().is_none() {
            return Ok(());
        }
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

    pub fn attach_job_cameras(&self, source: JobCameraSource) {
        let _ = self.cameras.set(source);
    }

    pub fn attach_camera_inventory(&self, source: CameraInventorySource) {
        let _ = self.camera_inventory.set(source);
    }

    pub async fn camera_inventory(&self) -> Option<Vec<hebbian_contracts::CameraListing>> {
        self.camera_inventory.get()?().await
    }

    #[must_use]
    pub fn history(&self) -> Option<&JobHistory> {
        self.job_history.get()
    }

    // INVARIANT: Attach before installing arms, so motion cannot begin without its history.
    pub fn attach_job_history(&self, path: &Path, sources: HistorySources) -> anyhow::Result<()> {
        self.job_history
            .set(JobHistory::open(path, sources)?)
            .map_err(|_| anyhow::anyhow!("Job history is already attached"))
    }

    pub fn attach_postgres_job_history(
        &self,
        database_url: &str,
        group: Arc<str>,
        sources: HistorySources,
    ) -> anyhow::Result<()> {
        self.job_history
            .set(JobHistory::open_postgres(database_url, group, sources)?)
            .map_err(|_| anyhow::anyhow!("Job history is already attached"))
    }

    #[must_use]
    pub fn arms(&self) -> Option<&BTreeMap<String, LinkHandle>> {
        self.assignment.get().map(|assignment| &assignment.links)
    }

    fn assigned_arms(&self) -> Result<&ArmAssignment, JobError> {
        self.assignment
            .get()
            .ok_or(JobError::Unavailable("Robot arms are not ready"))
    }

    // INVARIANT: Publish the links and their shared authority as one assignment.
    fn install_arms(
        &self,
        links: BTreeMap<String, LinkHandle>,
        authority: Arc<MotionAuthority>,
    ) -> bool {
        self.assignment
            .set(ArmAssignment { links, authority })
            .is_ok()
    }

    pub fn attach_arms(&self, arms: BTreeMap<String, LinkHandle>, authority: Arc<MotionAuthority>) {
        if !self.install_arms(arms.clone(), authority) {
            return;
        }
        let snapshot_arms = arms.clone();
        let snapshot_events = Arc::clone(&self.events);
        self.tasks
            .spawn(self.retired.clone().run_until_cancelled_owned(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(100));
                loop {
                    interval.tick().await;
                    if let Ok(Some(state)) =
                        tokio::time::timeout(Duration::from_secs(3), server_state(&snapshot_arms))
                            .await
                    {
                        snapshot_events.publish(ServerMessage::State {
                            state: Box::new(state),
                        });
                    } else {
                        snapshot_events.invalidate_server_state();
                    }
                }
            }));
        for (arm_name, link) in arms {
            let arm_events = Arc::clone(&self.events);
            let event_link = link.clone();
            self.tasks
                .spawn(self.retired.clone().run_until_cancelled_owned(async move {
                    loop {
                        let (client, mut frames) = event_link.connect(4096);
                        event_link.snapshot(client);
                        while let Some(frame) = frames.recv().await {
                            arm_events.publish(ServerMessage::Frame {
                                arm: arm_name.clone(),
                                frame: Box::new(frame),
                            });
                        }
                        event_link.disconnect(client);
                        arm_events.resync_arm(arm_name.clone());
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }));
            self.tasks.spawn(
                self.retired
                    .clone()
                    .run_until_cancelled_owned(interlocks::watch_arm(link, self.admission.clone())),
            );
        }
    }

    pub fn subscribe_with_snapshot(&self) -> Option<SnapshotSubscription> {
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

    pub fn subscribe_after(&self, sequence: u64) -> EventSubscription {
        self.events.subscribe_after(sequence)
    }

    #[cfg(all(test, feature = "http"))]
    pub(crate) fn test_events(&self) -> &EventJournal {
        &self.events
    }
}

impl Drop for JobRuntime {
    fn drop(&mut self) {
        self.retire();
    }
}
