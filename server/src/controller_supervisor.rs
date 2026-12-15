use std::collections::BTreeMap;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::controller_bridge::ServerSession;
use hebbian_rua_controller::controller_service::{ReadyController, serve_server_connection};
use hebbian_rua_controller::controller_transport::{ControllerConnection, ControllerInstanceId};
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_core::runtime::{AssignmentCheck, confirm_assignment};

use hebbian_contracts::{ControllerStatus, ReconnectRequest};

use crate::controller_pairing::PairingIssuer;
use crate::controller_process::{ControllerLaunch, ControllerProcess, PlantSelection};
use crate::recording::RecordingManager;

const WAITING_FOR_ASSIGNED_CONTROLLER: &str = "Waiting for the assigned controller";
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const CONTROLLER_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const CONTROLLER_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

enum ControllerPhase {
    Unmanaged,
    Parked,
    Starting,
    StartingWithIssue {
        reason: String,
    },
    AwaitingInitialRemote,
    AwaitingRemote {
        reason: String,
    },
    Online {
        readiness: ReadyController,
        configuration_id: uuid::Uuid,
    },
    Stopping,
    Unavailable {
        reason: String,
        guard_released: bool,
        reports: Vec<String>,
    },
    WaitingForGuard {
        reason: String,
        reports: Vec<String>,
    },
}

struct GuardObservation {
    released: bool,
    reports: Option<Vec<String>>,
}

impl GuardObservation {
    fn read(process: &mut ControllerProcess) -> Self {
        Self {
            released: process.guard_released(),
            reports: process.take_updated_reports(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LaunchDecision {
    Wait,
    Start,
}

#[deny(clippy::disallowed_methods)]
impl ControllerPhase {
    fn is_available(&self) -> bool {
        matches!(self, Self::Online { .. } | Self::Unmanaged)
    }

    fn reconnect_requested(&self) -> Result<Self, &'static str> {
        match self {
            Self::Unavailable {
                reason, reports, ..
            } => Ok(Self::WaitingForGuard {
                reason: reason.clone(),
                reports: reports.clone(),
            }),
            Self::Online { .. } => Err("The controller is already online"),
            Self::AwaitingInitialRemote | Self::AwaitingRemote { .. } => {
                Err("Start the assigned controller on the arm host")
            }
            Self::Unmanaged => Err("The server does not supervise a controller"),
            Self::Parked => Err("The controller is intentionally parked"),
            Self::Stopping => Err("The controller is stopping"),
            Self::Starting | Self::StartingWithIssue { .. } | Self::WaitingForGuard { .. } => {
                Err("Controller startup or recovery is already in progress")
            }
        }
    }

    fn poll_launch(&mut self, previous: Option<GuardObservation>) -> LaunchDecision {
        match self {
            Self::Starting => LaunchDecision::Start,
            Self::Unavailable {
                guard_released,
                reports,
                ..
            } => {
                if let Some(observation) = previous {
                    *guard_released = observation.released;
                    if let Some(updated) = observation.reports {
                        *reports = updated;
                    }
                }
                LaunchDecision::Wait
            }
            Self::WaitingForGuard { reports, .. } => {
                if let Some(observation) = previous {
                    if let Some(updated) = observation.reports {
                        *reports = updated;
                    }
                    if !observation.released {
                        return LaunchDecision::Wait;
                    }
                }
                *self = Self::Starting;
                LaunchDecision::Start
            }
            Self::Online { .. }
            | Self::StartingWithIssue { .. }
            | Self::Stopping
            | Self::Unmanaged
            | Self::Parked
            | Self::AwaitingInitialRemote
            | Self::AwaitingRemote { .. } => LaunchDecision::Wait,
        }
    }

    fn status(&self) -> ControllerStatus {
        match self {
            Self::Unmanaged => ControllerStatus::Unmanaged,
            Self::Parked => ControllerStatus::Unavailable {
                reason: "The controller is intentionally parked".into(),
                guard_released: true,
                reports: Vec::new(),
            },
            Self::Starting => ControllerStatus::Starting { reason: None },
            Self::StartingWithIssue { reason } => ControllerStatus::Starting {
                reason: Some(reason.clone()),
            },
            Self::Online { .. } => ControllerStatus::Online,
            Self::AwaitingInitialRemote => ControllerStatus::Unavailable {
                reason: WAITING_FOR_ASSIGNED_CONTROLLER.into(),
                guard_released: false,
                reports: Vec::new(),
            },
            Self::AwaitingRemote { reason } => ControllerStatus::Unavailable {
                reason: reason.clone(),
                guard_released: false,
                reports: Vec::new(),
            },
            Self::Stopping => ControllerStatus::Stopping,
            Self::Unavailable {
                reason,
                guard_released,
                reports,
            } => ControllerStatus::Unavailable {
                reason: reason.clone(),
                guard_released: *guard_released,
                reports: reports.clone(),
            },
            Self::WaitingForGuard { reason, reports } => ControllerStatus::WaitingForGuard {
                reason: reason.clone(),
                reports: reports.clone(),
            },
        }
    }
}

#[derive(Clone)]
pub struct ControllerSupervisor {
    group: Option<Arc<str>>,
    assignment: Arc<std::sync::OnceLock<AssignmentCheck>>,
    remote: Option<crate::controller_grpc::RemoteAdmissions>,
    pairing_issuer: Option<PairingIssuer>,
    phase: Arc<Mutex<ControllerPhase>>,
    wake_worker: mpsc::Sender<()>,
    recording: Arc<Mutex<Option<RecordingManager>>>,
}

impl ControllerSupervisor {
    #[must_use]
    pub fn parked() -> Self {
        Self {
            phase: Arc::new(Mutex::new(ControllerPhase::Parked)),
            ..Self::unmanaged()
        }
    }

    #[must_use]
    pub fn awaiting_remote_connection(&self) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|remote| remote.attachment.available_permits() == 1)
            && matches!(
                *self
                    .phase
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                ControllerPhase::AwaitingInitialRemote | ControllerPhase::AwaitingRemote { .. }
            )
    }

    pub fn reserve_attachment(
        &self,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, tokio::sync::TryAcquireError> {
        self.remote
            .as_ref()
            .map(|remote| remote.maintenance.clone().try_acquire_owned())
            .transpose()
    }

    #[must_use]
    pub fn matches_motor_attachment(&self, attachment: uuid::Uuid) -> bool {
        use hebbian_rua_controller::controller_transport::MotorAttachmentId;
        let phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        matches!(&*phase, ControllerPhase::Online { readiness, .. }
            if readiness.matches_attachment(MotorAttachmentId(*attachment.as_bytes())))
    }

    #[must_use]
    pub fn observation(&self) -> (ControllerStatus, Option<uuid::Uuid>, Option<uuid::Uuid>) {
        let phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*phase {
            ControllerPhase::Online {
                configuration_id,
                readiness,
            } => (
                phase.status(),
                Some(*configuration_id),
                readiness
                    .motor_runtime_id()
                    .map(|id| uuid::Uuid::from_bytes(id.0)),
            ),
            _ => (phase.status(), None, None),
        }
    }

    #[must_use]
    pub fn unmanaged() -> Self {
        let (wake_worker, _receiver) = mpsc::channel();
        Self {
            group: None,
            assignment: Arc::default(),
            remote: None,
            pairing_issuer: None,
            phase: Arc::new(Mutex::new(ControllerPhase::Unmanaged)),
            wake_worker,
            recording: Arc::new(Mutex::new(None)),
        }
    }

    #[must_use]
    pub fn status(&self) -> ControllerStatus {
        self.observation().0
    }

    pub fn availability_reader(&self) -> impl Fn() -> bool + Send + Sync + 'static + use<> {
        let phase = Arc::clone(&self.phase);
        move || {
            phase
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_available()
        }
    }

    fn set_phase(&self, phase: ControllerPhase) {
        let available = phase.is_available();
        *self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = phase;
        // INVARIANT: Recording reads availability under its state lock, so release the
        // phase lock before marking an interruption.
        let recording = self
            .recording
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(recording) = recording {
            recording.refresh_controller_availability();
            if !available {
                recording.mark_controller_interruption();
            }
        }
    }

    fn fence_motion(&self, motion_authority: &MotionAuthority) {
        if let Some(group) = self.group.as_deref() {
            motion_authority.controller_group_lost(group);
        } else {
            motion_authority.controller_lost();
        }
    }

    pub fn attach_assignment(&self, check: AssignmentCheck) {
        let _ = self.assignment.set(check);
    }

    async fn require_assignment(&self) -> Result<(), crate::web_types::Refusal> {
        if let Some(check) = self.assignment.get() {
            confirm_assignment(check).await.map_err(|reason| {
                crate::web_types::refusal(StatusCode::SERVICE_UNAVAILABLE, reason)
            })?;
        }
        Ok(())
    }

    pub fn attach_recording(&self, recording: &RecordingManager) {
        *self
            .recording
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(recording.clone());
        recording.refresh_controller_availability();
    }

    pub fn reconnect(&self) -> Result<(), &'static str> {
        let mut status = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = status.reconnect_requested()?;
        self.wake_worker
            .send(())
            .map_err(|_| "The controller supervisor stopped")?;
        *status = next;
        Ok(())
    }
}

pub struct ControllerWorker(JoinHandle<Option<ControllerProcess>>);

impl ControllerWorker {
    pub fn join(self, replacing_until_shutdown: Option<&AtomicBool>) -> anyhow::Result<()> {
        let previous = self
            .0
            .join()
            .map_err(|_| anyhow::anyhow!("Controller worker failed"))?;
        // INVARIANT: A local replacement must keep its predecessor's launch
        // files and USB ownership intact until the independent guard exits.
        if let (Some(mut process), Some(stopping)) = (previous, replacing_until_shutdown) {
            while !stopping.load(Ordering::Acquire) && !process.guard_released() {
                thread::sleep(POLL_INTERVAL);
            }
        }
        Ok(())
    }
}

// INVARIANT: Keep every handoff fenced until fresh controller feedback confirms readiness.
#[must_use]
pub fn start(
    group: Arc<str>,
    configuration: ControllerLaunch,
    session: ServerSession,
    links: BTreeMap<String, Arc<Link>>,
    motion_authority: Arc<MotionAuthority>,
    shutdown: Arc<AtomicBool>,
) -> (ControllerSupervisor, ControllerWorker) {
    let (wake_worker, wakeups) = mpsc::channel();
    let supervisor = ControllerSupervisor {
        group: Some(group),
        assignment: Arc::default(),
        remote: None,
        pairing_issuer: None,
        phase: Arc::new(Mutex::new(ControllerPhase::Starting)),
        wake_worker,
        recording: Arc::new(Mutex::new(None)),
    };
    let worker = supervisor.clone();
    supervisor.fence_motion(&motion_authority);
    for link in links.values() {
        link.controller_unavailable("The controller is starting".into());
    }
    let thread = thread::spawn(move || {
        run(
            &worker,
            &configuration,
            session,
            &links,
            &motion_authority,
            &shutdown,
            &wakeups,
        )
    });
    (supervisor, ControllerWorker(thread))
}

#[derive(Clone)]
pub struct RemoteControllerListener {
    pub activation: Option<crate::controller_grpc::ControllerActivation>,
    pub address: std::net::SocketAddr,
    pub credential: uuid::Uuid,
    pub identity: tonic::transport::Identity,
    pub usb_serials: BTreeMap<String, String>,
    pub pairing_code_file: Option<std::path::PathBuf>,
    pub pairing_issuer: Option<PairingIssuer>,
    pub trace_directories: BTreeMap<String, std::path::PathBuf>,
    pub trace_archive: Option<recordings::TraceArchive>,
}

pub fn start_remote(
    group: Arc<str>,
    configuration: RemoteControllerListener,
    arms: Vec<(String, std::path::PathBuf)>,
    mut session: ServerSession,
    links: BTreeMap<String, Arc<Link>>,
    motion_authority: Arc<MotionAuthority>,
    shutdown: Arc<AtomicBool>,
) -> anyhow::Result<(ControllerSupervisor, ControllerWorker)> {
    use crate::controller_grpc::{ControllerAssignment, ControllerIngress};
    use hebbian_rua_controller_cloud::wire::controller_link_server::ControllerLinkServer;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::{Server, ServerTlsConfig};

    let listener = std::net::TcpListener::bind(configuration.address)?;
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = {
        let _runtime_context = runtime.enter();
        tokio::net::TcpListener::from_std(listener)?
    };
    let published = crate::controller_bootstrap::PublishedConfiguration::load(
        arms,
        &configuration.usb_serials,
    )?;
    let configuration_id = published.id;
    let published = match &configuration.activation {
        Some(activation) => published.activate(activation.revision),
        None => published,
    };
    let (ingress, accepted) = ControllerIngress::new(
        configuration.credential.to_string(),
        ControllerAssignment::Provisioned(published),
        links.keys().cloned().collect(),
    );
    let ingress = ingress
        .with_activation(configuration.activation)
        .with_pairing_code_file(configuration.pairing_code_file)
        .with_trace_directories(configuration.trace_directories, configuration.trace_archive);
    let mut server =
        Server::builder().tls_config(ServerTlsConfig::new().identity(configuration.identity))?;
    let (wake_worker, _) = mpsc::channel();
    let supervisor = ControllerSupervisor {
        group: Some(group),
        assignment: Arc::default(),
        remote: Some(ingress.admissions.clone()),
        pairing_issuer: configuration.pairing_issuer,
        phase: Arc::new(Mutex::new(ControllerPhase::AwaitingInitialRemote)),
        wake_worker,
        recording: Arc::new(Mutex::new(None)),
    };
    supervisor.fence_motion(&motion_authority);
    for link in links.values() {
        link.controller_unavailable(WAITING_FOR_ASSIGNED_CONTROLLER.into());
    }
    let worker = supervisor.clone();
    let thread = thread::spawn(move || {
        let listener = runtime.spawn(async move {
            if let Err(error) = server
                .add_service(
                    ControllerLinkServer::new(ingress).max_encoding_message_size(
                        hebbian_rua_controller_cloud::CONFIGURATION_LIMIT,
                    ),
                )
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
            {
                tracing::error!(%error, "Remote controller listener stopped");
            }
        });
        while !shutdown.load(Ordering::Acquire) {
            let connection = match accepted.recv_timeout(POLL_INTERVAL) {
                Ok(connection) => connection,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            worker.set_phase(ControllerPhase::Starting);
            let instance = connection.instance();
            let reason = serve_connected_controller(
                connection,
                (instance, configuration_id),
                &mut session,
                &links,
                &motion_authority,
                &shutdown,
                &worker,
            )
            .err()
            .unwrap_or_else(|| "Controller shut down cleanly".into());
            worker.fence_motion(&motion_authority);
            for link in links.values() {
                link.controller_unavailable(reason.clone());
            }
            worker.set_phase(ControllerPhase::AwaitingRemote { reason });
        }
        listener.abort();
        None
    });
    Ok((supervisor, ControllerWorker(thread)))
}

fn start_connection(
    process: &mut ControllerProcess,
    shutdown: &AtomicBool,
    startup_timeout: Duration,
) -> Result<crate::controller_grpc::ServerConnection, String> {
    let started = Instant::now();
    while !shutdown.load(Ordering::Acquire) {
        if let Some(socket) = process.try_accept().map_err(|error| format!("{error:#}"))? {
            return Ok(socket);
        }
        if let Some(status) = process.try_wait().map_err(|error| format!("{error:#}"))? {
            return Err(format!("Controller exited during startup: {status}"));
        }
        if started.elapsed() >= startup_timeout {
            return Err("Controller startup timed out".into());
        }
        thread::sleep(POLL_INTERVAL);
    }
    Err("Server is shutting down".into())
}

fn wait_for_exit(process: &mut ControllerProcess) -> anyhow::Result<ExitStatus> {
    let deadline = Instant::now() + CONTROLLER_EXIT_TIMEOUT;
    loop {
        if let Some(status) = process.try_wait()? {
            return Ok(status);
        }
        anyhow::ensure!(Instant::now() < deadline, "Controller did not exit");
        thread::sleep(POLL_INTERVAL);
    }
}

fn finish_controller(process: &mut ControllerProcess, result: Result<(), String>) -> String {
    let result = result.and_then(|()| match wait_for_exit(process) {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("Controller exited during shutdown: {status}")),
        Err(error) => Err(format!("Controller shutdown failed: {error:#}")),
    });
    match result {
        Ok(()) => {
            tracing::info!("Controller shut down cleanly");
            "Controller shut down cleanly".into()
        }
        Err(reason) => {
            tracing::warn!(%reason, "Motor controller unavailable");
            if let Err(error) = process
                .stop_controller()
                .and_then(|()| wait_for_exit(process))
            {
                tracing::error!(error = %format_args!("{error:#}"), "Could not stop the controller");
            }
            reason
        }
    }
}

fn run(
    supervisor: &ControllerSupervisor,
    configuration: &ControllerLaunch,
    mut session: ServerSession,
    links: &BTreeMap<String, Arc<Link>>,
    motion_authority: &MotionAuthority,
    shutdown: &AtomicBool,
    wakeups: &mpsc::Receiver<()>,
) -> Option<ControllerProcess> {
    let mut startup_timeout = CONTROLLER_CONNECT_TIMEOUT;
    if matches!(configuration.plant, PlantSelection::Simulator { .. }) {
        // WHY: The child accepts each plant and reads its hello before connecting
        // to the server. Allow those sequential waits on top of normal startup.
        for link in links.values() {
            if let Some(timeouts) = link.handle().config().simulator_timeouts() {
                startup_timeout = startup_timeout
                    .saturating_add(timeouts.connect)
                    .saturating_add(timeouts.reply);
            }
        }
    }
    let mut previous: Option<ControllerProcess> = None;
    let mut first_launch = true;
    while !shutdown.load(Ordering::Acquire) {
        let observation = previous.as_mut().map(GuardObservation::read);
        let decision = supervisor
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .poll_launch(observation);
        if decision == LaunchDecision::Wait {
            match wakeups.recv_timeout(POLL_INTERVAL) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        // WHY: A queued relaunch may wait for the previous guard after
        // the operator's request has returned. Recheck before opening USB.
        if !first_launch
            && let Some(check) = supervisor.assignment.get()
            && let Err(reason) = check()
        {
            supervisor.set_phase(ControllerPhase::Unavailable {
                reason: reason.to_owned(),
                guard_released: true,
                reports: Vec::new(),
            });
            continue;
        }
        first_launch = false;
        previous = None;
        let mut process = match ControllerProcess::start(configuration) {
            Ok(process) => process,
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "Cannot start controller");
                supervisor.set_phase(ControllerPhase::Unavailable {
                    reason: format!("Controller startup failed: {error:#}"),
                    guard_released: true,
                    reports: Vec::new(),
                });
                continue;
            }
        };
        let connection = start_connection(&mut process, shutdown, startup_timeout);
        let result = connection.and_then(|socket| {
            serve_connected_controller(
                socket,
                (process.instance(), process.configuration_id),
                &mut session,
                links,
                motion_authority,
                shutdown,
                supervisor,
            )
        });
        let reason = finish_controller(&mut process, result);
        supervisor.fence_motion(motion_authority);
        for link in links.values() {
            link.controller_unavailable(reason.clone());
        }
        let guard_released = process.guard_released();
        // INVARIANT: Publish the recoverable status once so a queued reconnect stays visible.
        supervisor.set_phase(ControllerPhase::Unavailable {
            reason,
            guard_released,
            reports: process.take_updated_reports().unwrap_or_default(),
        });
        previous = Some(process);
    }
    previous
}

fn serve_connected_controller(
    socket: impl ControllerConnection,
    (instance, configuration_id): (ControllerInstanceId, uuid::Uuid),
    session: &mut ServerSession,
    links: &BTreeMap<String, Arc<Link>>,
    motion_authority: &MotionAuthority,
    shutdown: &AtomicBool,
    supervisor: &ControllerSupervisor,
) -> Result<(), String> {
    serve_server_connection(
        socket,
        instance,
        session,
        links,
        shutdown,
        |reason| supervisor.set_phase(ControllerPhase::StartingWithIssue { reason }),
        |ready| {
            if let Some(group) = supervisor.group.as_deref() {
                ready.restore_group_motion_authority(motion_authority, group);
            } else {
                ready.restore_motion_authority(motion_authority);
            }
            for link in links.values() {
                link.publish_log(hebbian_contracts::LoggedEvent::controller_available());
            }
            supervisor.set_phase(ControllerPhase::Online {
                readiness: ready,
                configuration_id,
            });
        },
        || {
            supervisor.fence_motion(motion_authority);
            supervisor.set_phase(ControllerPhase::Stopping);
        },
    )
    .map_err(|error| {
        tracing::warn!(group = ?supervisor.group, %error, "Controller connection ended");
        format!("Controller connection ended: {error}")
    })
}

#[derive(serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum DeploymentReadiness {
    AwaitingInitialConnection,
    FeedbackRequired,
}

pub fn group_router(supervisors: BTreeMap<String, ControllerSupervisor>) -> Router {
    use crate::web_types::refusal;
    use axum::extract::Path;

    async fn statuses(
        State(supervisors): State<BTreeMap<String, ControllerSupervisor>>,
    ) -> Json<BTreeMap<String, ControllerStatus>> {
        Json(
            supervisors
                .iter()
                .map(|(name, supervisor)| (name.clone(), supervisor.status()))
                .collect(),
        )
    }

    async fn group_status(
        State(supervisors): State<BTreeMap<String, ControllerSupervisor>>,
        Path(group): Path<String>,
    ) -> Result<Json<ControllerStatus>, crate::web_types::Refusal> {
        supervisors
            .get(&group)
            .map(|supervisor| Json(supervisor.status()))
            .ok_or_else(unknown_controller_group)
    }

    async fn deployment_readiness(
        State(supervisors): State<BTreeMap<String, ControllerSupervisor>>,
        Path(group): Path<String>,
    ) -> Result<Json<DeploymentReadiness>, crate::web_types::Refusal> {
        let supervisor = supervisors
            .get(&group)
            .ok_or_else(unknown_controller_group)?;
        let phase = supervisor
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(Json(
            if matches!(
                *phase,
                ControllerPhase::AwaitingInitialRemote | ControllerPhase::Parked
            ) {
                DeploymentReadiness::AwaitingInitialConnection
            } else {
                DeploymentReadiness::FeedbackRequired
            },
        ))
    }

    fn unknown_controller_group() -> crate::web_types::Refusal {
        refusal(StatusCode::NOT_FOUND, "Unknown controller group")
    }

    async fn issue_group_pairing_code(
        State(supervisors): State<BTreeMap<String, ControllerSupervisor>>,
        Path(group): Path<String>,
        headers: axum::http::HeaderMap,
    ) -> Result<axum::response::Response, crate::web_types::Refusal> {
        let supervisor = supervisors
            .get(&group)
            .ok_or_else(unknown_controller_group)?;
        let issuer = supervisor
            .pairing_issuer
            .as_ref()
            .ok_or_else(unknown_controller_group)?;
        supervisor.require_assignment().await?;
        issuer.issue(&headers).await
    }

    async fn reconnect_group(
        State(supervisors): State<BTreeMap<String, ControllerSupervisor>>,
        Path(group): Path<String>,
        Json(request): Json<ReconnectRequest>,
    ) -> Result<Json<ControllerStatus>, crate::web_types::Refusal> {
        let supervisor = supervisors
            .get(&group)
            .ok_or_else(unknown_controller_group)?;
        if !request.supported {
            return Err(refusal(
                StatusCode::BAD_REQUEST,
                "Support the arm before reconnecting",
            ));
        }
        supervisor.require_assignment().await?;
        supervisor
            .reconnect()
            .map_err(|reason| refusal(StatusCode::CONFLICT, reason))?;
        Ok(Json(supervisor.status()))
    }

    Router::new()
        .route("/controllers", get(statuses))
        .route("/controllers/{group}", get(group_status))
        .route(
            "/controllers/{group}/deployment-readiness",
            get(deployment_readiness),
        )
        .route("/controllers/{group}/reconnect", post(reconnect_group))
        .route(
            "/controllers/{group}/pairing-code",
            post(issue_group_pairing_code),
        )
        .with_state(supervisors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_accepts_a_remote_controller_after_it_disconnects() {
        let attachment = Arc::new(tokio::sync::Semaphore::new(1));
        let supervisor = ControllerSupervisor {
            remote: Some(crate::controller_grpc::RemoteAdmissions {
                maintenance: Arc::new(tokio::sync::Semaphore::new(1)),
                attachment: Arc::clone(&attachment),
            }),
            ..ControllerSupervisor::unmanaged()
        };
        supervisor.set_phase(ControllerPhase::AwaitingInitialRemote);
        assert!(supervisor.awaiting_remote_connection());

        supervisor.set_phase(ControllerPhase::AwaitingRemote {
            reason: "Controller connection ended".into(),
        });
        let pending_attachment = attachment.try_acquire().unwrap();
        assert!(!supervisor.awaiting_remote_connection());
        drop(pending_attachment);
        assert!(supervisor.awaiting_remote_connection());
    }

    #[test]
    fn deployment_readiness_distinguishes_initial_waiting_from_a_lost_connection()
    -> anyhow::Result<()> {
        use hebbian_rua_core::server_api::{DiscardTelemetry, HttpServer};

        let supervisor = ControllerSupervisor::unmanaged();
        supervisor.set_phase(ControllerPhase::AwaitingInitialRemote);
        let groups = BTreeMap::from([("remote".to_owned(), supervisor.clone())]);
        let server = HttpServer::start(
            "127.0.0.1:0",
            vec![],
            Arc::new(DiscardTelemetry),
            Arc::default(),
            |_, _| Ok(group_router(groups)),
        )?;
        let address = server.local_address();
        server.runtime_handle().block_on(async {
            let client = reqwest::Client::new();
            let readiness = || async {
                client
                    .get(format!(
                        "http://{address}/controllers/remote/deployment-readiness"
                    ))
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<serde_json::Value>()
                    .await
            };
            assert_eq!(readiness().await?["state"], "awaiting_initial_connection");
            supervisor.set_phase(ControllerPhase::AwaitingRemote {
                reason: "Controller connection ended".to_owned(),
            });
            assert_eq!(readiness().await?["state"], "feedback_required");
            Ok::<_, reqwest::Error>(())
        })?;
        Ok(())
    }

    #[test]
    fn pairing_codes_require_the_assigned_group_issuer_and_redeem_once() -> anyhow::Result<()> {
        use hebbian_rua_core::server_api::{DiscardTelemetry, HttpServer};
        use reqwest::StatusCode;

        let directory = tempfile::tempdir()?;
        let left_code_file = directory.path().join("left.pairing");
        let right_code_file = directory.path().join("right.pairing");
        let left_credential = uuid::Uuid::new_v4();
        let right_credential = uuid::Uuid::new_v4();
        let supervisor = |path, credential| {
            let mut supervisor = ControllerSupervisor::unmanaged();
            supervisor.pairing_issuer = Some(PairingIssuer::new(path, credential));
            supervisor
        };
        let groups = BTreeMap::from([
            (
                "left".to_owned(),
                supervisor(left_code_file.clone(), left_credential),
            ),
            (
                "right".to_owned(),
                supervisor(right_code_file.clone(), right_credential),
            ),
            ("local".to_owned(), ControllerSupervisor::unmanaged()),
        ]);
        let server = HttpServer::start(
            "127.0.0.1:0",
            vec![],
            Arc::new(DiscardTelemetry),
            Arc::default(),
            |_, _| Ok(group_router(groups)),
        )?;
        let address = server.local_address();
        let code = server.runtime_handle().block_on(async {
            let client = reqwest::Client::new();
            let request =
                |group| client.post(format!("http://{address}/controllers/{group}/pairing-code"));
            assert_eq!(
                request("left").send().await?.status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                request("left")
                    .bearer_auth(uuid::Uuid::new_v4())
                    .send()
                    .await?
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                request("left")
                    .bearer_auth(right_credential)
                    .send()
                    .await?
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                request("local")
                    .bearer_auth(left_credential)
                    .send()
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            assert!(!left_code_file.exists());
            let response = request("left")
                .bearer_auth(left_credential)
                .send()
                .await?
                .error_for_status()?;
            assert_eq!(response.headers()["Cache-Control"], "no-store");
            Ok::<_, reqwest::Error>(
                response
                    .json::<hebbian_contracts::ControllerPairingCode>()
                    .await?
                    .code,
            )
        })?;
        let code = uuid::Uuid::parse_str(&code)?;
        assert!(!right_code_file.exists());
        assert!(crate::controller_pairing::redeem_code(
            &left_code_file,
            code
        )?);
        assert!(!crate::controller_pairing::redeem_code(
            &left_code_file,
            code
        )?);
        server.close();
        Ok(())
    }

    #[test]
    fn reconnect_requires_both_an_operator_request_and_guard_release() {
        let mut phase = ControllerPhase::Unavailable {
            reason: "Controller exited".into(),
            guard_released: false,
            reports: vec![],
        };
        assert_eq!(
            phase.poll_launch(Some(GuardObservation {
                released: true,
                reports: None,
            })),
            LaunchDecision::Wait
        );
        phase = phase.reconnect_requested().unwrap();
        assert_eq!(
            phase.poll_launch(Some(GuardObservation {
                released: false,
                reports: Some(vec!["Releasing motors".into()]),
            })),
            LaunchDecision::Wait
        );
        assert!(
            matches!(phase.status(), ControllerStatus::WaitingForGuard {reports, ..}
            if reports == ["Releasing motors"])
        );
        assert!(phase.reconnect_requested().is_err());
        assert_eq!(
            phase.poll_launch(Some(GuardObservation {
                released: true,
                reports: None,
            })),
            LaunchDecision::Start
        );
        assert!(matches!(phase.status(), ControllerStatus::Starting { .. }));
    }

    #[test]
    fn a_failed_spawn_can_be_retried_without_a_previous_process() {
        let mut phase = ControllerPhase::Unavailable {
            reason: "Spawn failed".into(),
            guard_released: true,
            reports: vec![],
        };
        assert_eq!(phase.poll_launch(None), LaunchDecision::Wait);
        phase = phase.reconnect_requested().unwrap();
        assert_eq!(phase.poll_launch(None), LaunchDecision::Start);
    }
}
