use crate::child_process_group::{ChildProcessGroup, ProcessExit};
use crate::web_types::Refusal;
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use hebbian_contracts::{
    CONTROLLER_INTERRUPTION_MARKER, RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE, RecordingStatus,
    RecordingWarning,
};
use hebbian_rua_core::server_api::{AgentTaskActivity, AssignmentCheck};
use nix::sys::signal::Signal;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    process::Command,
    sync::{oneshot, watch},
    time::Duration,
};
const CONTROLLER_RECORDING_GRACE: Duration = Duration::from_secs(15);
const AGENT_RECORDING_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

pub struct RecordingConfiguration {
    pub credentials: server_access::Credentials,
    pub room: String,
    pub camera_rooms: BTreeMap<String, SharedRecordingNotice>,
    pub directory: PathBuf,
    pub executable: PathBuf,
    pub archive: Option<recordings::RecordingArchive>,
}
impl RecordingConfiguration {
    async fn announce(&self, enabled: bool) {
        let mut updates = tokio::task::JoinSet::new();
        for (room, notice) in &self.camera_rooms {
            let (room, notice, credentials) =
                (room.clone(), notice.clone(), self.credentials.clone());
            updates.spawn(async move {
                if let Err(error) = notice.publish(&credentials, &room).await {
                    tracing::warn!(%error, %room, "Shared camera recording announcement failed");
                }
            });
        }
        if let Err(error) = self
            .credentials
            .announce_recording(&self.room, enabled)
            .await
        {
            tracing::warn!(%error, "Recording announcement failed");
        }
        while let Some(result) = updates.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "Shared camera recording announcement task failed");
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SharedRecordingNotice {
    active_groups: Arc<Mutex<BTreeSet<String>>>,
    publishing: Arc<tokio::sync::Mutex<()>>,
}

impl SharedRecordingNotice {
    fn set_group_recording(&self, group: &str, recording: bool) {
        let mut active = self
            .active_groups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recording {
            active.insert(group.to_owned());
        } else {
            active.remove(group);
        }
    }

    fn is_recording(&self) -> bool {
        !self
            .active_groups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    async fn publish(
        &self,
        credentials: &server_access::Credentials,
        room: &str,
    ) -> Result<(), server_access::AccessError> {
        // INVARIANT: Serialize writes from different groups and read the aggregate after taking the lock.
        let _publishing = self.publishing.lock().await;
        credentials
            .announce_recording(room, self.is_recording())
            .await
    }
}

#[derive(Clone)]
pub struct RecordingManager {
    admission: Arc<std::sync::OnceLock<AssignmentCheck>>,
    server_url: String,
    recording: Option<Arc<RecordingConfiguration>>,
    announcements: watch::Sender<RecordingAnnouncement>,
    announced: watch::Receiver<u64>,
    state: Arc<Mutex<RecordingState>>,
    pending_starts: watch::Sender<()>,
    controller_available: Arc<dyn Fn() -> bool + Send + Sync>,
    controller_online: watch::Sender<bool>,
    shutting_down: Arc<AtomicBool>,
    ended: watch::Sender<()>,
    archive_uploads: watch::Sender<BTreeSet<String>>,
}

#[derive(Clone, Copy, Default)]
struct RecordingAnnouncement {
    enabled: bool,
    revision: u64,
}

struct RecordingSession {
    name: String,
    controller_interrupted: bool,
    agent: Option<AgentRecording>,
}

struct AgentRecording {
    task_id: String,
    activity: watch::Sender<()>,
}

#[derive(Clone, Copy)]
enum RecordingStart {
    New,
    StartOrJoin,
}

enum RecordingState {
    Idle,
    Recording {
        session: RecordingSession,
        stop: oneshot::Sender<()>,
    },
    Stopping(RecordingSession),
    Finished {
        name: String,
        warning: Option<RecordingWarning>,
    },
    Failed {
        name: String,
        detail: String,
    },
}

enum RecordingStartDecision<'session> {
    Launch,
    Join(&'session str),
}

impl RecordingState {
    fn decide_start(
        &self,
        request: RecordingStart,
        shutting_down: bool,
        configured: bool,
    ) -> Result<RecordingStartDecision<'_>, &'static str> {
        if shutting_down {
            return Err("The server is shutting down");
        }
        match (self, request) {
            (Self::Recording { session, .. }, RecordingStart::StartOrJoin) => {
                Ok(RecordingStartDecision::Join(&session.name))
            }
            (Self::Stopping(_), RecordingStart::StartOrJoin) => Err("A recording is stopping"),
            (Self::Recording { .. } | Self::Stopping(_), RecordingStart::New) => {
                Err("A recording is already active")
            }
            (Self::Idle | Self::Finished { .. } | Self::Failed { .. }, _) => {
                if configured {
                    Ok(RecordingStartDecision::Launch)
                } else {
                    Err("LiveKit recording is not configured")
                }
            }
        }
    }

    fn active_session(&self) -> Option<&RecordingSession> {
        match self {
            Self::Recording { session, .. } | Self::Stopping(session) => Some(session),
            Self::Idle | Self::Finished { .. } | Self::Failed { .. } => None,
        }
    }

    fn stop(&mut self, expected_name: Option<&str>) -> Option<oneshot::Sender<()>> {
        if let Some(expected) = expected_name
            && self.active_session()?.name != expected
        {
            return None;
        }
        match std::mem::replace(self, Self::Idle) {
            Self::Recording { session, stop } => {
                *self = Self::Stopping(session);
                Some(stop)
            }
            state => {
                *self = state;
                None
            }
        }
    }
}

#[deny(clippy::disallowed_methods)]
fn finalized_recording(
    recording_name: String,
    controller_interrupted: bool,
    finalized: std::io::Result<ProcessExit>,
) -> RecordingState {
    let outcome = match finalized {
        Ok(ProcessExit::Requested(status)) if status.success() => Ok(controller_interrupted),
        Ok(ProcessExit::Requested(status))
            if status.code() == Some(i32::from(RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE)) =>
        {
            Ok(true)
        }
        Ok(ProcessExit::Requested(status)) => Err(format!(
            "Recorder finalized with {status}; inspect the recording status for details"
        )),
        Ok(ProcessExit::Unexpected(status)) => {
            Err(format!("Recorder exited unexpectedly: {status}"))
        }
        Err(error) => Err(error.to_string()),
    };
    match outcome {
        Ok(interrupted) => RecordingState::Finished {
            name: recording_name,
            warning: interrupted.then_some(RecordingWarning::ControllerInterrupted),
        },
        Err(detail) => RecordingState::Failed {
            name: recording_name,
            detail,
        },
    }
}

async fn wait_for_controller_outage(mut online: watch::Receiver<bool>) {
    loop {
        let available = *online.borrow_and_update();
        if !available {
            tokio::select! {
                biased;
                update = online.changed() => {
                    if update.is_err() {
                        return;
                    }
                }
                () = tokio::time::sleep(CONTROLLER_RECORDING_GRACE) => return,
            }
        } else if online.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_for_agent_inactivity(activity: Option<watch::Receiver<()>>) {
    let Some(mut activity) = activity else {
        return std::future::pending().await;
    };
    while let Ok(Ok(())) =
        tokio::time::timeout(AGENT_RECORDING_IDLE_TIMEOUT, activity.changed()).await
    {}
}

impl RecordingManager {
    #[must_use]
    pub fn new(
        configuration: Option<RecordingConfiguration>,
        server_url: String,
        controller_available: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        let recording = configuration.map(Arc::new);
        let controller_online = watch::Sender::new(controller_available());
        let (announcements, mut receiver) = watch::channel(RecordingAnnouncement::default());
        let (completed, announced) = watch::channel(0);
        let configuration = recording.clone();
        // INVARIANT: Keep only the latest desired state while a request is in flight.
        // No recording state lock is held during the HTTP calls.
        tokio::spawn(async move {
            while receiver.changed().await.is_ok() {
                let announcement = *receiver.borrow_and_update();
                if let Some(configuration) = &configuration {
                    configuration.announce(announcement.enabled).await;
                }
                completed.send_replace(announcement.revision);
            }
        });
        Self {
            server_url,
            admission: Arc::default(),
            recording,
            announcements,
            announced,
            state: Arc::new(Mutex::new(RecordingState::Idle)),
            pending_starts: watch::Sender::new(()),
            controller_available: Arc::new(controller_available),
            controller_online,
            shutting_down: Arc::new(AtomicBool::new(false)),
            ended: watch::Sender::new(()),
            archive_uploads: watch::Sender::new(BTreeSet::new()),
        }
    }

    fn mark_interruption_file(&self, name: &str) -> Result<(), String> {
        let configuration = self
            .recording
            .as_ref()
            .ok_or("Recording is not configured")?;
        let directory = configuration.directory.join(name);
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        std::fs::write(
            directory.join(CONTROLLER_INTERRUPTION_MARKER),
            "Motor controller unavailable during recording",
        )
        .map_err(|error| error.to_string())
    }

    // INVARIANT: Preserve controller loss even when recording stops before telemetry arrives.
    pub fn mark_controller_interruption(&self) {
        let recording_name = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (RecordingState::Recording { session, .. } | RecordingState::Stopping(session)) =
                &mut *state
            else {
                return;
            };
            session.controller_interrupted = true;
            session.name.clone()
        };
        if let Err(error) = self.mark_interruption_file(&recording_name) {
            tracing::warn!(%error, "Could not mark the recording's controller interruption");
        }
    }

    pub fn refresh_controller_availability(&self) {
        // INVARIANT: Serialize reads and publication so older notifications cannot
        // overwrite a newer aggregate status.
        self.controller_online.send_if_modified(|online| {
            let available = (self.controller_available)();
            std::mem::replace(online, available) != available
        });
    }

    #[must_use]
    pub fn archive_upload_pending(&self, name: &str) -> bool {
        self.archive_uploads.borrow().contains(name)
    }

    #[must_use]
    pub fn active_recording(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_session()
            .map(|session| session.name.clone())
    }
    #[must_use]
    pub fn recording_status(&self) -> RecordingStatus {
        match &*self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            RecordingState::Idle => RecordingStatus::Idle,
            RecordingState::Recording { session, .. } => RecordingStatus::Recording {
                name: session.name.clone(),
            },
            RecordingState::Stopping(session) => RecordingStatus::Stopping {
                name: session.name.clone(),
            },
            RecordingState::Finished { name, warning } => RecordingStatus::Finished {
                name: name.clone(),
                warning: *warning,
            },
            RecordingState::Failed { name, detail } => RecordingStatus::Failed {
                name: name.clone(),
                detail: detail.clone(),
            },
        }
    }
    pub fn start_recording(&self) -> Result<String, String> {
        self.start(RecordingStart::New, None)
    }

    pub fn ensure_recording(&self) -> Result<String, String> {
        self.start(RecordingStart::StartOrJoin, None)
    }

    pub fn agent_task_activity(
        &self,
        task_id: &str,
        activity: AgentTaskActivity,
    ) -> Option<String> {
        if let AgentTaskActivity::Started { record } = activity {
            if record && let Err(error) = self.start(RecordingStart::New, Some(task_id)) {
                tracing::info!(%task_id, %error, "Agent recording did not start");
                return Some(error);
            }
            return None;
        }
        let recording_to_stop = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let RecordingState::Recording { session, .. } = &*state else {
                return None;
            };
            let agent = session
                .agent
                .as_ref()
                .filter(|owner| owner.task_id == task_id)?;
            match activity {
                AgentTaskActivity::Progress => {
                    agent.activity.send_replace(());
                    return None;
                }
                AgentTaskActivity::Finished => session.name.clone(),
                AgentTaskActivity::Started { .. } => return None,
            }
        };
        self.stop_matching_recording(Some(&recording_to_stop));
        None
    }

    pub fn require_authorization(&self, check: AssignmentCheck) {
        let _ = self.admission.set(check);
    }

    fn start(&self, request: RecordingStart, run_id: Option<&str>) -> Result<String, String> {
        // WHY: The store check can wait on persistence and may revoke an
        // existing session. Stop and finalization must still acquire the lock.
        let pending = self.pending_starts.subscribe();
        if let Some(check) = self.admission.get() {
            check()?;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.has_changed().unwrap_or(true) {
            return Err("Recording start was canceled".to_owned());
        }
        match state.decide_start(
            request,
            self.shutting_down.load(Ordering::Acquire),
            self.recording.is_some(),
        )? {
            RecordingStartDecision::Join(name) => return Ok(name.to_owned()),
            RecordingStartDecision::Launch => {}
        }
        let started_at_milliseconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_millis();
        let name = format!(
            "{started_at_milliseconds}-{}",
            uuid::Uuid::new_v4().simple()
        );
        self.refresh_controller_availability();
        let controller_interrupted = !*self.controller_online.borrow();
        // INVARIANT: An ensure caller can only join a recording whose process has launched.
        let recorder = match self.launch_recorder(&name, controller_interrupted) {
            Ok(process) => process,
            Err(detail) => {
                *state = RecordingState::Failed {
                    name,
                    detail: detail.clone(),
                };
                return Err(detail);
            }
        };
        let agent = run_id.map(|task_id| AgentRecording {
            task_id: task_id.to_owned(),
            activity: watch::Sender::new(()),
        });
        let agent_activity = agent.as_ref().map(|owner| owner.activity.subscribe());
        let (stop, stopped) = oneshot::channel();
        *state = RecordingState::Recording {
            session: RecordingSession {
                name: name.clone(),
                controller_interrupted,
                agent,
            },
            stop,
        };
        self.announce(true);
        drop(state);
        let source = match (run_id, request) {
            (Some(_), _) => "agent",
            (None, RecordingStart::New) => "manual_or_unattributed",
            (None, RecordingStart::StartOrJoin) => "ensure",
        };
        tracing::info!(recording = %name, source, ?run_id, "Recording started");
        let manager = self.clone();
        let recording_name = name.clone();
        let controller_online = self.controller_online.subscribe();
        tokio::spawn(async move {
            let shutdown = async {
                tokio::select! {
                    _ = stopped => {}
                    () = wait_for_controller_outage(controller_online) => {
                        tracing::info!(recording = %recording_name, "Stopping recording after sustained controller disconnect");
                        manager.stop_matching_recording(Some(&recording_name));
                    }
                    () = wait_for_agent_inactivity(agent_activity) => {
                        tracing::info!(recording = %recording_name, "Stopping recording after agent inactivity");
                        manager.stop_matching_recording(Some(&recording_name));
                    }
                }
            };
            let finalized = recorder
                .wait_or_stop(
                    shutdown,
                    &[
                        (Signal::SIGINT, Duration::from_secs(10)),
                        (Signal::SIGTERM, Duration::from_secs(5)),
                    ],
                    |line| {
                        let _ = writeln!(std::io::stderr().lock(), "Recorder: {line}");
                    },
                )
                .await;
            manager.finish_capture(recording_name, finalized).await;
        });
        Ok(name)
    }

    async fn finish_capture(
        &self,
        recording_name: String,
        finalized: std::io::Result<ProcessExit>,
    ) {
        self.announce(false);
        let upload = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let controller_interrupted = !(self.controller_available)()
                || state
                    .active_session()
                    .is_some_and(|session| session.controller_interrupted);
            let terminal =
                finalized_recording(recording_name.clone(), controller_interrupted, finalized);
            let upload = matches!(terminal, RecordingState::Finished { .. })
                && self
                    .recording
                    .as_ref()
                    .is_some_and(|config| config.archive.is_some());
            if upload {
                // INVARIANT: Protect deletion before exposing capture completion.
                self.archive_uploads.send_modify(|pending| {
                    pending.insert(recording_name.clone());
                });
            }
            *state = terminal;
            upload
        };
        self.ended.send_replace(());
        if upload {
            if let Err(error) = self.archive_recording(&recording_name).await {
                tracing::warn!(%error, "Recording archive upload failed");
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(&*state, RecordingState::Finished { name, .. } if name == &recording_name)
                {
                    *state = RecordingState::Failed {
                        name: recording_name.clone(),
                        detail:
                            "Recording upload failed. The local file is available for recovery."
                                .into(),
                    };
                }
            }
            self.archive_uploads.send_modify(|pending| {
                pending.remove(&recording_name);
            });
        }
    }

    async fn archive_recording(&self, name: &str) -> Result<(), recordings::Error> {
        let Some((configuration, archive)) = self.recording.as_ref().and_then(|configuration| {
            configuration
                .archive
                .as_ref()
                .map(|archive| (configuration, archive))
        }) else {
            return Ok(());
        };
        let path = configuration.directory.join(name).join("recording.mcap");
        archive.upload(name, &path).await?;
        if let Err(error) = tokio::fs::remove_file(path).await {
            tracing::warn!(%error, "Cannot remove uploaded recording from local disk");
        }
        Ok(())
    }

    fn announce(&self, enabled: bool) {
        if let Some(configuration) = &self.recording {
            for notice in configuration.camera_rooms.values() {
                notice.set_group_recording(&configuration.room, enabled);
            }
        }
        self.announcements.send_modify(|announcement| {
            announcement.enabled = enabled;
            announcement.revision += 1;
        });
    }

    pub fn stop_recording(&self) {
        self.stop_matching_recording(None);
    }

    fn stop_matching_recording(&self, expected_name: Option<&str>) {
        let signal = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let signal = state.stop(expected_name);
            if expected_name.is_none() || signal.is_some() {
                self.pending_starts.send_replace(());
            }
            signal
        };
        if let Some(stop) = signal {
            let _ = stop.send(());
        }
    }
    pub fn close_admission(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    // INVARIANT: Close admission and finish recording/announcement work before dropping the
    // server runtime so pending finalization is not abandoned.
    pub async fn shutdown(&self) {
        self.close_admission();
        self.stop_recording();
        self.wait_until_inactive().await;
        let _ = self
            .archive_uploads
            .subscribe()
            .wait_for(BTreeSet::is_empty)
            .await;
        let revision = self.announcements.borrow().revision;
        let mut announced = self.announced.clone();
        if announced
            .wait_for(|completed| *completed >= revision)
            .await
            .is_err()
        {
            tracing::warn!("Recording announcement worker stopped before shutdown completed");
        }
    }

    pub async fn wait_until_inactive(&self) {
        let mut ended = self.ended.subscribe();
        while self.is_active() {
            if ended.changed().await.is_err() {
                return;
            }
        }
    }
    #[must_use]
    pub fn ready_for_maintenance(&self) -> bool {
        self.pending_starts.receiver_count() == 0
            && !self.is_active()
            && self.archive_uploads.borrow().is_empty()
            && *self.announced.borrow() >= self.announcements.borrow().revision
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_session()
            .is_some()
    }
    fn launch_recorder(
        &self,
        name: &str,
        controller_interrupted: bool,
    ) -> Result<ChildProcessGroup, String> {
        let configuration = self
            .recording
            .as_ref()
            .ok_or("LiveKit recording is not configured")?;
        let mut server_url =
            reqwest::Url::parse(&self.server_url).map_err(|error| error.to_string());
        server_url = server_url.and_then(|mut url| {
            let scheme = match url.scheme() {
                "http" | "ws" => "http",
                "https" | "wss" => "https",
                scheme => return Err(format!("unsupported server URL scheme: {scheme}")),
            };
            url.set_scheme(scheme)
                .map_err(|()| "invalid server URL".to_owned())?;
            url.set_query(None);
            url.set_fragment(None);
            Ok(url)
        });
        let server_url = server_url?;
        if controller_interrupted {
            self.mark_interruption_file(name)?;
        }
        ChildProcessGroup::spawn(
            Command::new(&configuration.executable)
                .args(["record", "--room", &configuration.room, "--directory"])
                .arg(configuration.directory.join(name))
                .args(
                    configuration
                        .camera_rooms
                        .keys()
                        .flat_map(|room| ["--camera-room", room.as_str()]),
                )
                .args(["--server-url", server_url.as_str()])
                .args(["--server-pid", &std::process::id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null()),
        )
        .map_err(|error| error.to_string())
    }
}

pub fn router(manager: RecordingManager) -> Router {
    Router::new()
        .route("/recording/start", post(start_recording))
        .route("/recording/ensure", post(ensure_recording))
        .route("/recording/status", get(recording_status))
        .route("/recording/stop", post(stop_recording))
        .with_state(manager)
}

fn conflict(detail: String) -> Refusal {
    crate::web_types::refusal(StatusCode::CONFLICT, detail)
}

async fn recording_status(State(manager): State<RecordingManager>) -> Json<RecordingStatus> {
    Json(manager.recording_status())
}

async fn start_recording(State(manager): State<RecordingManager>) -> Result<Json<String>, Refusal> {
    launch_recording(manager, RecordingStart::New).await
}

async fn ensure_recording(
    State(manager): State<RecordingManager>,
) -> Result<Json<String>, Refusal> {
    launch_recording(manager, RecordingStart::StartOrJoin).await
}

async fn launch_recording(
    manager: RecordingManager,
    request: RecordingStart,
) -> Result<Json<String>, Refusal> {
    tokio::task::spawn_blocking(move || manager.start(request, None))
        .await
        .map_err(|_| conflict("Recording service unavailable".to_owned()))?
        .map(Json)
        .map_err(conflict)
}

#[derive(serde::Deserialize)]
struct StopRecordingQuery {
    name: Option<String>,
}

async fn stop_recording(
    State(manager): State<RecordingManager>,
    Query(query): Query<StopRecordingQuery>,
) -> Json<()> {
    manager.stop_matching_recording(query.name.as_deref());
    Json(())
}

#[cfg(test)]
mod tests;
