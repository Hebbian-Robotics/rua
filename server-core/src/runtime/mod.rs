mod admission;
mod artifact_workspace;
mod command_service;
mod compiled_jobs;
mod disable;
mod events;
mod execution_registry;
mod executor;
mod history;
mod interactive;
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
use hebbian_rua_controller::motion_authority::{GenerationTicket, MotionAuthority};
use job_images::JobImages;
use submissions::ControlIdLedger;

pub use command_service::CommandError;
pub use compiled_jobs::{JobCompilation, RetainedJobArtifact};
pub use events::{EventSubscription, ServerEvent, StreamNotice, StreamPayload};
pub use execution_registry::ExecutionRefusal;
pub use history::{AgentEventReceipt, HistorySources, JobHistory, PostgresHistoryPool};
pub use job_images::JobCameraSource;
pub use jobs::JobError;
pub use previews::PosePreviewBatchError;
pub use required_cameras::CameraInventorySource;
pub use session::{
    CONNECTION_REQUIRED, ClientAccount, ClientConnection, ClientIdentity, RobotSessions,
    SessionOrigin, SessionRecord,
};
pub use state::{control_group_state, server_state};
pub use submissions::{CommandOutcomeUnknown, RequestError};

// WHY: These are not part of the request, so a retry from another connection still
// matches the original.
#[derive(Clone, Debug, Default)]
pub struct SubmissionContext {
    pub trace: Option<hebbian_contracts::TraceContext>,
    pub authority: WorkAuthority,
}

#[derive(Clone, Debug)]
pub enum WorkAuthority {
    Client(Option<hebbian_contracts::ConnectionId>),
    // ROBOT-SAFETY: Disabling a control group never needs a session, so neither does the
    // return home that comes first. The ticket cancels it if anyone stops the control group.
    ReturnHome {
        control_group: String,
        ticket: GenerationTicket,
    },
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

struct ControlGroupAssignment {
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
    assignment: OnceLock<ControlGroupAssignment>,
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

    pub fn require_session(&self, sessions: RobotSessions) {
        let _ = self.sessions.set(sessions);
    }

    fn ensure_connected(&self, context: &SubmissionContext) -> Result<(), String> {
        match (self.sessions.get(), &context.authority) {
            (Some(sessions), WorkAuthority::Client(connection_id)) => {
                sessions.require_connection(connection_id.as_ref())
            }
            (None, _) | (_, WorkAuthority::ReturnHome { .. }) => Ok(()),
        }
    }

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
        if let Some(control_groups) = self.control_groups() {
            for (control_group, link) in control_groups {
                if let Err(error) = link.interrupt(None) {
                    tracing::warn!(%control_group, detail = %error.detail, "Cannot queue stop on superseded controller");
                }
            }
        }
    }

    // INVARIANT: Check behind queued admission decisions while the caller excludes new requests.
    pub async fn ready_for_maintenance(&self) -> bool {
        self.assignment.get().is_some() && !self.has_unfinished_work().await
    }

    pub async fn has_unfinished_work(&self) -> bool {
        self.admission
            .with_operations(|operations| operations.has_unfinished_work())
            .await
            .unwrap_or(true)
            || self
                .assignment
                .get()
                .is_some_and(|assignment| assignment.authority.has_reservations())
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
        let Some(control_groups) = self
            .control_groups()
            .filter(|control_groups| !control_groups.is_empty())
        else {
            return Err(unavailable);
        };
        let deadline = tokio::time::Instant::now() + MAX_LIVE_FEEDBACK_AGE;
        for control_group in control_groups.values() {
            let Some(view) = tokio::time::timeout_at(deadline, control_group.view())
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
                Some(hebbian_contracts::ControlGroupMode::Faulted) => {
                    return Err("Resolve the controller fault before starting new work");
                }
                None | Some(hebbian_contracts::ControlGroupMode::Disconnected) => {
                    return Err(unavailable);
                }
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

    // INVARIANT: Attach before installing control groups, so motion cannot begin without its history.
    pub fn attach_job_history(&self, path: &Path, sources: HistorySources) -> anyhow::Result<()> {
        self.job_history
            .set(JobHistory::open(path, sources)?)
            .map_err(|_| anyhow::anyhow!("Job history is already attached"))
    }

    pub fn attach_postgres_job_history(
        &self,
        pool: &PostgresHistoryPool,
        group: Arc<str>,
        sources: HistorySources,
    ) -> anyhow::Result<()> {
        self.job_history
            .set(JobHistory::open_postgres(pool, group, sources))
            .map_err(|_| anyhow::anyhow!("Job history is already attached"))
    }

    #[must_use]
    pub fn control_groups(&self) -> Option<&BTreeMap<String, LinkHandle>> {
        self.assignment.get().map(|assignment| &assignment.links)
    }

    fn assigned_control_groups(&self) -> Result<&ControlGroupAssignment, JobError> {
        self.assignment
            .get()
            .ok_or(JobError::Unavailable("Robot control groups are not ready"))
    }

    // INVARIANT: Publish the links and their shared authority as one assignment.
    fn install_control_groups(
        &self,
        links: BTreeMap<String, LinkHandle>,
        authority: Arc<MotionAuthority>,
    ) -> bool {
        self.assignment
            .set(ControlGroupAssignment { links, authority })
            .is_ok()
    }

    pub fn attach_control_groups(
        &self,
        control_groups: BTreeMap<String, LinkHandle>,
        authority: Arc<MotionAuthority>,
    ) {
        if !self.install_control_groups(control_groups.clone(), authority) {
            return;
        }
        let snapshot_control_groups = control_groups.clone();
        let snapshot_events = Arc::clone(&self.events);
        self.tasks
            .spawn(self.retired.clone().run_until_cancelled_owned(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(100));
                loop {
                    interval.tick().await;
                    if let Ok(Some(state)) = tokio::time::timeout(
                        Duration::from_secs(3),
                        server_state(&snapshot_control_groups),
                    )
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
        for (control_group_name, link) in control_groups {
            let control_group_events = Arc::clone(&self.events);
            let event_link = link.clone();
            self.tasks
                .spawn(self.retired.clone().run_until_cancelled_owned(async move {
                    loop {
                        let (client, mut frames) = event_link.connect(4096);
                        event_link.snapshot(client);
                        while let Some(frame) = frames.recv().await {
                            control_group_events.publish(ServerMessage::Frame {
                                control_group: control_group_name.clone(),
                                frame: Box::new(frame),
                            });
                        }
                        event_link.disconnect(client);
                        control_group_events.resync_control_group(control_group_name.clone());
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }));
            self.tasks
                .spawn(self.retired.clone().run_until_cancelled_owned(
                    interlocks::watch_control_group(link, self.admission.clone()),
                ));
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
}

impl Drop for JobRuntime {
    fn drop(&mut self) {
        self.retire();
    }
}

#[cfg(test)]
#[cfg(feature = "http")]
mod event_http_tests {
    use crate::server_api::{DiscardTelemetry, HttpServer};
    use hebbian_rua_controller::config::ControllerConfig;
    use hebbian_rua_controller::control_link::Link;
    use hebbian_rua_controller::controller_endpoint::ControllerEndpoint;
    use hebbian_rua_controller::motion_authority::MotionAuthority;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    fn server() -> HttpServer {
        HttpServer::start(
            "127.0.0.1:0",
            vec![],
            Arc::new(DiscardTelemetry),
            Arc::default(),
            |_, _| Ok(axum::Router::new()),
        )
        .unwrap()
    }

    fn attach_control_group(
        server: &HttpServer,
        control_group: &str,
    ) -> (Link, ControllerEndpoint) {
        let config = ControllerConfig::parse(crate::TEST_CONTROLLER_CONFIG).unwrap();
        let authority = Arc::new(MotionAuthority::new());
        let (link, endpoint) = Link::new(&config, Arc::clone(&authority)).unwrap();
        server.job_runtime().attach_control_groups(
            BTreeMap::from([(control_group.to_owned(), link.handle())]),
            authority,
        );
        (link, endpoint)
    }

    // INVARIANT: Exactly one event per call; unconsumed bytes survive for the next call.
    struct EventStream {
        response: reqwest::Response,
        buffered: Vec<u8>,
    }

    impl EventStream {
        fn new(response: reqwest::Response) -> Self {
            Self {
                response,
                buffered: Vec::new(),
            }
        }

        async fn next_event(&mut self) -> String {
            loop {
                if let Some(boundary) = self
                    .buffered
                    .windows(2)
                    .position(|window| window == b"\n\n")
                {
                    let event = self.buffered[..boundary].to_vec();
                    self.buffered.drain(..boundary + 2);
                    return String::from_utf8(event).unwrap();
                }
                let chunk = tokio::time::timeout(Duration::from_secs(2), self.response.chunk())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                self.buffered.extend_from_slice(&chunk);
            }
        }
    }

    fn parse_event(raw: &str) -> (String, String, serde_json::Value) {
        let kind = raw
            .lines()
            .find_map(|line| line.strip_prefix("event: "))
            .unwrap_or_default()
            .to_owned();
        let id = raw
            .lines()
            .find_map(|line| line.strip_prefix("id: "))
            .unwrap_or_default()
            .to_owned();
        let data = raw
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .map_or(serde_json::Value::Null, |line| {
                serde_json::from_str(line).unwrap()
            });
        (kind, id, data)
    }

    fn event_sequence(id: &str) -> u64 {
        id.rsplit_once(':')
            .and_then(|(_, sequence)| sequence.parse().ok())
            .unwrap()
    }

    async fn wait_for_event_stream(client: &reqwest::Client, url: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let status = client.get(url).send().await.unwrap().status();
            if status == reqwest::StatusCode::OK {
                return;
            }
            assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
            assert!(
                tokio::time::Instant::now() < deadline,
                "server snapshot did not become ready"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn http_stream_resumes_after_the_delivered_event() {
        let server = server();
        let (link, _endpoint) = attach_control_group(&server, "replayed");
        let mut link = Some(link);
        let url = format!("http://{}/events", server.local_address());
        let client = reqwest::Client::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            wait_for_event_stream(&client, &url).await;
            let mut first = EventStream::new(
                client
                    .get(&url)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap(),
            );
            let snapshot = first.next_event().await;
            let (kind, cursor, _) = parse_event(&snapshot);
            assert_eq!(kind, "snapshot");
            let mut previous_sequence = event_sequence(&cursor);
            drop(first);

            link.take().unwrap().close();
            let mut resumed = EventStream::new(
                client
                    .get(&url)
                    .header("Last-Event-ID", cursor)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap(),
            );
            let mut saw_replayed_resync = false;
            for _ in 0..32 {
                let raw = resumed.next_event().await;
                let (kind, id, data) = parse_event(&raw);
                if kind != "server" {
                    continue;
                }
                let sequence = event_sequence(&id);
                assert!(
                    sequence > previous_sequence,
                    "event {sequence} was not after cursor sequence {previous_sequence}: {raw}"
                );
                previous_sequence = sequence;
                if data["kind"] == "resync_required" && data["control_group"] == "replayed" {
                    saw_replayed_resync = true;
                    break;
                }
            }
            assert!(
                saw_replayed_resync,
                "the control group resync was not replayed"
            );
        });
        server.close();
    }

    #[test]
    fn snapshot_recovery_requires_a_ready_server_state() {
        let server = server();
        let url = format!("http://{}/events", server.local_address());
        let client = reqwest::Client::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert_eq!(
                client.get(&url).send().await.unwrap().status(),
                reqwest::StatusCode::SERVICE_UNAVAILABLE
            );

            let (link, _endpoint) = attach_control_group(&server, "snapshot-arm");
            wait_for_event_stream(&client, &url).await;
            for headers in [vec![], vec![("Last-Event-ID", "old-instance:1")]] {
                let mut request = client.get(&url);
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                let response = request.send().await.unwrap().error_for_status().unwrap();
                let raw = EventStream::new(response).next_event().await;
                let (kind, _, snapshot) = parse_event(&raw);
                assert_eq!(kind, "snapshot");
                assert_eq!(
                    snapshot["server_instance_id"],
                    server.job_runtime().instance_id()
                );
                let items = snapshot["items"].as_array().unwrap();
                assert!(
                    items.iter().any(|item| {
                        item["kind"] == "state"
                            && item["state"]["control_groups"].as_array().is_some_and(
                                |control_groups| {
                                    control_groups.iter().any(|control_group| {
                                        control_group["control_group"] == "snapshot-arm"
                                    })
                                },
                            )
                    }),
                    "snapshot lacks the production-published control group state: {snapshot}"
                );
                assert!(
                    items.iter().any(|item| {
                        item["kind"] == "frame" && item["control_group"] == "snapshot-arm"
                    }),
                    "snapshot lacks the production-published control group frame: {snapshot}"
                );
            }

            // WHY: The publisher legitimately restores availability within one 100 ms
            // cycle, so a single 503 assertion races the republish. An observed 503 is
            // only possible once invalidation removed the snapshot, so each cursor is
            // proven the first time it surfaces; re-invalidating converges without
            // ever admitting a false pass.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut unproven = vec![None, Some("old-instance:1")];
            while !unproven.is_empty() {
                server.job_runtime().events.invalidate_server_state();
                let mut remaining = Vec::new();
                for cursor in unproven {
                    let mut request = client.get(&url);
                    if let Some(cursor) = cursor {
                        request = request.header("Last-Event-ID", cursor);
                    }
                    if request.send().await.unwrap().status()
                        != reqwest::StatusCode::SERVICE_UNAVAILABLE
                    {
                        remaining.push(cursor);
                    }
                }
                unproven = remaining;
                assert!(
                    unproven.is_empty() || tokio::time::Instant::now() < deadline,
                    "invalidation never made the event stream unavailable"
                );
            }
            link.close();
        });
        server.close();
    }
}
