use crate::child_process_group::{ChildProcessGroup, ProcessExit};
use crate::web::TelemetrySource;
use crate::web_types::Refusal;
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use hebbian_contracts::{
    CONTROLLER_INTERRUPTION_MARKER, RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE, RECORDER_READY,
    RecordingStatus, RecordingWarning,
};
use hebbian_rua_core::runtime::{AssignmentCheck, confirm_assignment};
use hebbian_rua_core::server_api::AgentTaskActivity;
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
    io::AsyncReadExt,
    process::{ChildStdout, Command},
    sync::{oneshot, watch},
    time::Duration,
};
const RECORDER_START_TIMEOUT: Duration = Duration::from_secs(8);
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
    async fn announce(&self, enabled: bool, camera_rooms: BTreeMap<String, SharedRecordingNotice>) {
        let mut updates = tokio::task::JoinSet::new();
        for (room, notice) in camera_rooms {
            let credentials = self.credentials.clone();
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
    telemetry: TelemetrySource,
    recording: Option<Arc<RecordingConfiguration>>,
    camera_rooms: Arc<Mutex<BTreeMap<String, SharedRecordingNotice>>>,
    announcements: watch::Sender<RecordingAnnouncement>,
    pending_camera_announcements: Arc<Mutex<CameraRooms>>,
    announced: watch::Receiver<u64>,
    state: Arc<Mutex<RecordingState>>,
    pending_starts: watch::Sender<()>,
    controller_available: Arc<dyn Fn() -> bool + Send + Sync>,
    controller_online: watch::Sender<bool>,
    shutting_down: Arc<AtomicBool>,
    archive_uploads: watch::Sender<BTreeSet<String>>,
}

#[derive(Clone, Copy, Default)]
struct RecordingAnnouncement {
    enabled: bool,
    revision: u64,
}

type CameraRooms = BTreeMap<String, SharedRecordingNotice>;

struct RecordingCameraRooms {
    directory: tempfile::TempDir,
    rooms: CameraRooms,
}

impl RecordingCameraRooms {
    fn write(&self) -> std::io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(self.directory.path())?;
        serde_json::to_writer(&mut file, &self.rooms.keys().collect::<Vec<_>>())?;
        file.persist(self.path())?;
        Ok(())
    }

    fn path(&self) -> PathBuf {
        self.directory.path().join("rooms.json")
    }
}

struct RecordingSession {
    name: String,
    controller_interrupted: bool,
    camera_rooms: Option<RecordingCameraRooms>,
    agent: Option<AgentRecording>,
    stop: Option<oneshot::Sender<()>>,
    status: watch::Sender<RecordingStatus>,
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
    Inactive(RecordingStatus),
    Active(RecordingSession),
}

impl RecordingState {
    fn active_session(&self) -> Option<&RecordingSession> {
        match self {
            Self::Active(session) => Some(session),
            Self::Inactive(_) => None,
        }
    }

    fn stop(
        &mut self,
        pending_starts: &watch::Sender<()>,
    ) -> Option<watch::Receiver<RecordingStatus>> {
        pending_starts.send_replace(());
        let Self::Active(session) = self else {
            return None;
        };
        if let Some(stop) = session.stop.take() {
            session.status.send_replace(RecordingStatus::Stopping {
                name: session.name.clone(),
            });
            let _ = stop.send(());
        }
        Some(session.status.subscribe())
    }
}

async fn wait_for_recorder(mut output: ChildStdout) -> std::io::Result<()> {
    let mut message = [0; RECORDER_READY.len()];
    tokio::time::timeout(RECORDER_START_TIMEOUT, output.read_exact(&mut message))
        .await
        .map_err(|_| {
            std::io::Error::other("Recorder timed out waiting for the first server snapshot")
        })?
        .map_err(|error| {
            std::io::Error::other(format!("Recorder failed before startup completed: {error}"))
        })?;
    if message != RECORDER_READY {
        return Err(std::io::Error::other("Invalid recorder readiness signal"));
    }
    Ok(())
}

async fn wait_for_finalization(mut status: watch::Receiver<RecordingStatus>) -> Result<(), String> {
    let terminal = status
        .wait_for(|status| {
            matches!(
                status,
                RecordingStatus::Finished { .. } | RecordingStatus::Failed { .. }
            )
        })
        .await
        .map_err(|_| "Recording ended without a final status")?;
    if let RecordingStatus::Failed { detail, .. } = &*terminal {
        return Err(detail.clone());
    }
    Ok(())
}

#[deny(clippy::disallowed_methods)]
fn finalized_recording(
    recording_name: String,
    controller_interrupted: bool,
    finalized: std::io::Result<ProcessExit>,
) -> RecordingStatus {
    let outcome = match finalized {
        Ok(ProcessExit::Requested(status)) if status.success() => Ok(controller_interrupted),
        Ok(ProcessExit::Requested(status))
            if status.code() == Some(i32::from(RECORDER_CONTROLLER_INTERRUPTED_EXIT_CODE)) =>
        {
            Ok(true)
        }
        Ok(ProcessExit::Requested(status)) => Err(format!(
            "Recorder failed to finalize the archive ({status})"
        )),
        Ok(ProcessExit::Unexpected(status)) => {
            Err(format!("Recorder exited unexpectedly: {status}"))
        }
        Err(error) => Err(error.to_string()),
    };
    match outcome {
        Ok(interrupted) => RecordingStatus::Finished {
            name: recording_name,
            warning: interrupted.then_some(RecordingWarning::ControllerInterrupted),
        },
        Err(detail) => RecordingStatus::Failed {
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
        telemetry: TelemetrySource,
        controller_available: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        let recording = configuration.map(Arc::new);
        let controller_online = watch::Sender::new(controller_available());
        let (announcements, mut receiver) = watch::channel(RecordingAnnouncement::default());
        let (completed, announced) = watch::channel(0);
        let configuration = recording.clone();
        let pending_camera_announcements = Arc::new(Mutex::new(CameraRooms::new()));
        let pending = Arc::clone(&pending_camera_announcements);
        // INVARIANT: Keep only the latest desired state while a request is in flight.
        // No recording state lock is held during the HTTP calls.
        tokio::spawn(async move {
            while receiver.changed().await.is_ok() {
                let announcement = *receiver.borrow_and_update();
                let camera_rooms = std::mem::take(
                    &mut *pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                if let Some(configuration) = &configuration {
                    configuration
                        .announce(announcement.enabled, camera_rooms)
                        .await;
                }
                completed.send_replace(announcement.revision);
            }
        });
        Self {
            telemetry,
            admission: Arc::default(),
            camera_rooms: Arc::new(Mutex::new(
                recording
                    .as_ref()
                    .map_or_else(BTreeMap::new, |configuration| {
                        configuration.camera_rooms.clone()
                    }),
            )),
            recording,
            announcements,
            pending_camera_announcements,
            announced,
            state: Arc::new(Mutex::new(RecordingState::Inactive(RecordingStatus::Idle))),
            pending_starts: watch::Sender::new(()),
            controller_available: Arc::new(controller_available),
            controller_online,
            shutting_down: Arc::new(AtomicBool::new(false)),
            archive_uploads: watch::Sender::new(BTreeSet::new()),
        }
    }

    pub(crate) fn replace_camera_rooms(&self, desired: CameraRooms) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut current = self
            .camera_rooms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = if let RecordingState::Active(session) = &mut *state
            && let Some(camera_rooms) = &mut session.camera_rooms
        {
            let previous = camera_rooms.rooms.clone();
            camera_rooms
                .rooms
                .retain(|room, _| desired.contains_key(room));
            let removed: CameraRooms = previous
                .into_iter()
                .filter(|(room, _)| !camera_rooms.rooms.contains_key(room))
                .collect();
            if !removed.is_empty()
                && let Err(error) = camera_rooms.write()
            {
                tracing::warn!(%error, "Could not update recording camera permissions");
                // WHY: Close the recording if the recorder cannot observe a revoked room.
                state.stop(&self.pending_starts);
            }
            removed
        } else {
            BTreeMap::new()
        };
        *current = desired;
        if let Some(configuration) = &self.recording
            && !removed.is_empty()
        {
            for notice in removed.values() {
                notice.set_group_recording(&configuration.room, false);
            }
            self.queue_announcement(None, removed);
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
            let RecordingState::Active(session) = &mut *state else {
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
            RecordingState::Inactive(status) => status.clone(),
            RecordingState::Active(session) => session.status.borrow().clone(),
        }
    }

    pub async fn start_recording(&self) -> Result<String, String> {
        self.start(RecordingStart::New, None).await
    }

    pub async fn ensure_recording(&self) -> Result<String, String> {
        self.start(RecordingStart::StartOrJoin, None).await
    }

    pub async fn agent_task_activity(
        &self,
        task_id: &str,
        activity: AgentTaskActivity,
    ) -> Option<String> {
        if let AgentTaskActivity::Started { record } = activity {
            if record && let Err(error) = self.start(RecordingStart::New, Some(task_id)).await {
                tracing::info!(%task_id, %error, "Agent recording did not start");
                return Some(error);
            }
            return None;
        }
        let completion = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let owner = state
                .active_session()?
                .agent
                .as_ref()
                .filter(|owner| owner.task_id == task_id)?;
            if matches!(activity, AgentTaskActivity::Progress) {
                owner.activity.send_replace(());
                return None;
            }
            state.stop(&self.pending_starts)?
        };
        wait_for_finalization(completion).await.err()
    }

    pub fn require_authorization(&self, check: AssignmentCheck) {
        let _ = self.admission.set(check);
    }

    async fn start(&self, request: RecordingStart, run_id: Option<&str>) -> Result<String, String> {
        let mut status = self.begin_recording(request, run_id).await?;
        let result = status
            .wait_for(|status| !matches!(status, RecordingStatus::Starting { .. }))
            .await
            .map_err(|_| "Recorder disappeared during startup")?;
        match &*result {
            RecordingStatus::Recording { name } => Ok(name.clone()),
            RecordingStatus::Failed { detail, .. } => Err(detail.clone()),
            _ => Err("Recording stopped during startup".into()),
        }
    }

    async fn begin_recording(
        &self,
        request: RecordingStart,
        run_id: Option<&str>,
    ) -> Result<watch::Receiver<RecordingStatus>, String> {
        // WHY: The store check can wait on persistence and may revoke an
        // existing session. Stop and finalization must still acquire the lock.
        let pending = self.pending_starts.subscribe();
        if let Some(check) = self.admission.get() {
            confirm_assignment(check).await?;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.has_changed().unwrap_or(true) {
            return Err("Recording start was canceled".to_owned());
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return Err("The server is shutting down".into());
        }
        if let Some(session) = state.active_session() {
            return match request {
                RecordingStart::New => Err("A recording is already active".into()),
                RecordingStart::StartOrJoin if session.stop.is_none() => {
                    Err("A recording is stopping".into())
                }
                RecordingStart::StartOrJoin => Ok(session.status.subscribe()),
            };
        }
        if self.recording.is_none() {
            return Err("LiveKit recording is not configured".into());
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
        let rooms = self
            .camera_rooms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let camera_rooms = if rooms.is_empty() {
            None
        } else {
            let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
            let camera_rooms = RecordingCameraRooms { directory, rooms };
            camera_rooms.write().map_err(|error| error.to_string())?;
            Some(camera_rooms)
        };
        let (recorder, output) =
            match self.launch_recorder(&name, controller_interrupted, camera_rooms.as_ref()) {
                Ok(process) => process,
                Err(detail) => {
                    *state = RecordingState::Inactive(RecordingStatus::Failed {
                        name,
                        detail: detail.clone(),
                    });
                    return Err(detail);
                }
            };
        let agent = run_id.map(|task_id| AgentRecording {
            task_id: task_id.to_owned(),
            activity: watch::Sender::new(()),
        });
        let agent_activity = agent.as_ref().map(|owner| owner.activity.subscribe());
        let (stop, stopped) = oneshot::channel();
        // INVARIANT: Each capture owns its status channel so a later start cannot replace
        // the result seen by callers still waiting for this capture.
        let (status, progress) = watch::channel(RecordingStatus::Starting { name: name.clone() });
        *state = RecordingState::Active(RecordingSession {
            name: name.clone(),
            controller_interrupted,
            camera_rooms,
            agent,
            stop: Some(stop),
            status,
        });
        drop(state);
        let source = match (run_id, request) {
            (Some(_), _) => "agent",
            (None, RecordingStart::New) => "manual_or_unattributed",
            (None, RecordingStart::StartOrJoin) => "ensure",
        };
        tracing::info!(recording = %name, source, ?run_id, "Starting recording");
        tokio::spawn(self.clone().supervise_recording(
            name,
            recorder,
            output,
            stopped,
            agent_activity,
        ));
        Ok(progress)
    }

    async fn supervise_recording(
        self,
        recording_name: String,
        recorder: ChildProcessGroup,
        output: ChildStdout,
        stopped: oneshot::Receiver<()>,
        agent_activity: Option<watch::Receiver<()>>,
    ) {
        let mut startup = Ok(());
        let shutdown = async {
            // WHY: Even an early stop must wait for the recorder to install signal
            // handlers and write the initial snapshot before sending SIGINT.
            startup = wait_for_recorder(output).await;
            if startup.is_err() {
                return;
            }
            self.mark_ready();
            tokio::select! {
                _ = stopped => {}
                () = wait_for_controller_outage(self.controller_online.subscribe()) => {
                    tracing::info!(recording = %recording_name, "Stopping recording after sustained controller disconnect");
                    self.stop_matching_recording(Some(&recording_name));
                }
                () = wait_for_agent_inactivity(agent_activity) => {
                    tracing::info!(recording = %recording_name, "Stopping recording after agent inactivity");
                    self.stop_matching_recording(Some(&recording_name));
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
        self.finish_capture(recording_name, startup.and(finalized))
            .await;
    }

    fn mark_ready(&self) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = state.active_session()
            && session.stop.is_some()
        {
            self.announce(true, Some(session));
            session.status.send_replace(RecordingStatus::Recording {
                name: session.name.clone(),
            });
            tracing::info!(recording = %session.name, "Recording started");
        }
    }

    async fn finish_capture(
        &self,
        recording_name: String,
        finalized: std::io::Result<ProcessExit>,
    ) {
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
            let upload = matches!(terminal, RecordingStatus::Finished { .. })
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
            if let RecordingStatus::Failed { detail, .. } = &terminal {
                tracing::warn!(recording = %recording_name, %detail, "Recording failed");
            }
            if let Some(session) = state.active_session() {
                self.announce(false, Some(session));
                session.status.send_replace(terminal.clone());
            }
            *state = RecordingState::Inactive(terminal);
            upload
        };
        if upload {
            if let Err(error) = self.archive_recording(&recording_name).await {
                tracing::warn!(%error, "Recording archive upload failed");
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(&*state, RecordingState::Inactive(RecordingStatus::Finished { name, .. }) if name == &recording_name)
                {
                    *state = RecordingState::Inactive(RecordingStatus::Failed {
                        name: recording_name.clone(),
                        detail:
                            "Recording upload failed. The local file is available for recovery."
                                .into(),
                    });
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

    fn announce(&self, enabled: bool, session: Option<&RecordingSession>) {
        let camera_rooms = session
            .and_then(|session| session.camera_rooms.as_ref())
            .map_or_else(BTreeMap::new, |camera_rooms| camera_rooms.rooms.clone());
        if let Some(configuration) = &self.recording {
            for notice in camera_rooms.values() {
                notice.set_group_recording(&configuration.room, enabled);
            }
        }
        self.queue_announcement(Some(enabled), camera_rooms);
    }

    fn queue_announcement(&self, enabled: Option<bool>, camera_rooms: CameraRooms) {
        self.pending_camera_announcements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(camera_rooms);
        self.announcements.send_modify(|announcement| {
            if let Some(enabled) = enabled {
                announcement.enabled = enabled;
            }
            announcement.revision += 1;
        });
    }

    pub fn stop_recording(&self) {
        self.stop_matching_recording(None);
    }

    fn stop_matching_recording(
        &self,
        expected_name: Option<&str>,
    ) -> Option<watch::Receiver<RecordingStatus>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(expected) = expected_name
            && state.active_session()?.name != expected
        {
            return None;
        }
        state.stop(&self.pending_starts)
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
        let status = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_session()
            .map(|session| session.status.subscribe());
        if let Some(status) = status {
            let _ = wait_for_finalization(status).await;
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
        camera_rooms: Option<&RecordingCameraRooms>,
    ) -> Result<(ChildProcessGroup, ChildStdout), String> {
        let configuration = self
            .recording
            .as_ref()
            .ok_or("LiveKit recording is not configured")?;
        if controller_interrupted {
            self.mark_interruption_file(name)?;
        }
        let mut command = Command::new(&configuration.executable);
        command
            .args(["record", "--room", &configuration.room, "--directory"])
            .arg(configuration.directory.join(name));
        if let Some(camera_rooms) = camera_rooms {
            command
                .arg("--camera-rooms-file")
                .arg(camera_rooms.path())
                .args(
                    camera_rooms
                        .rooms
                        .keys()
                        .flat_map(|room| ["--camera-room", room.as_str()]),
                );
        }
        command
            .args(self.telemetry.arguments())
            .envs(self.telemetry.environment())
            .args(["--server-pid", &std::process::id().to_string()])
            .arg("--notify-ready")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let mut recorder =
            ChildProcessGroup::spawn(&mut command).map_err(|error| error.to_string())?;
        let output = recorder
            .take_stdout()
            .ok_or("Recorder readiness pipe unavailable")?;
        Ok((recorder, output))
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
    manager.start_recording().await.map(Json).map_err(conflict)
}

async fn ensure_recording(
    State(manager): State<RecordingManager>,
) -> Result<Json<String>, Refusal> {
    manager.ensure_recording().await.map(Json).map_err(conflict)
}

#[derive(serde::Deserialize)]
struct StopRecordingQuery {
    name: Option<String>,
}

async fn stop_recording(
    State(manager): State<RecordingManager>,
    Query(query): Query<StopRecordingQuery>,
) -> Result<Json<()>, Refusal> {
    if let Some(status) = manager.stop_matching_recording(query.name.as_deref()) {
        wait_for_finalization(status).await.map_err(|detail| {
            crate::web_types::refusal(StatusCode::INTERNAL_SERVER_ERROR, detail)
        })?;
    }
    Ok(Json(()))
}

#[cfg(test)]
mod tests;
