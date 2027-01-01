use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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

use hebbian_contracts::ControllerStatus;

use crate::controller_connection::SharedAssignment;
use crate::controller_pairing::{PairingIssuer, PairingSource};
use crate::recording::RecordingManager;

const WAITING_FOR_ASSIGNED_CONTROLLER: &str = "Waiting for the assigned controller";
const POLL_INTERVAL: Duration = Duration::from_millis(50);

enum ControllerPhase {
    Unmanaged,
    Starting,
    StartingWithIssue {
        reason: String,
    },
    AwaitingController {
        reason: String,
    },
    Online {
        readiness: ReadyController,
        configuration_id: uuid::Uuid,
    },
    Stopping,
}

#[deny(clippy::disallowed_methods)]
impl ControllerPhase {
    fn is_available(&self) -> bool {
        matches!(self, Self::Online { .. } | Self::Unmanaged)
    }

    fn status(&self) -> ControllerStatus {
        match self {
            Self::Unmanaged => ControllerStatus::Unmanaged,
            Self::Starting => ControllerStatus::Starting { reason: None },
            Self::StartingWithIssue { reason } => ControllerStatus::Starting {
                reason: Some(reason.clone()),
            },
            Self::Online { .. } => ControllerStatus::Online,
            Self::AwaitingController { reason } => ControllerStatus::Unavailable {
                reason: reason.clone(),
            },
            Self::Stopping => ControllerStatus::Stopping,
        }
    }
}

#[derive(Clone)]
pub struct ControllerSupervisor {
    group: Option<Arc<str>>,
    assignment: Arc<std::sync::OnceLock<AssignmentCheck>>,
    admissions: Option<crate::controller_grpc::ControllerAdmissions>,
    pairing_issuer: Option<PairingIssuer>,
    phase: Arc<Mutex<ControllerPhase>>,
    recording: Arc<Mutex<Option<RecordingManager>>>,
}

impl ControllerSupervisor {
    #[must_use]
    pub fn awaiting_connection(&self) -> bool {
        self.admissions
            .as_ref()
            .is_some_and(|admissions| admissions.attachment.available_permits() == 1)
            && matches!(
                *self
                    .phase
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                ControllerPhase::AwaitingController { .. }
            )
    }

    pub fn reserve_attachment(
        &self,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, tokio::sync::TryAcquireError> {
        self.admissions
            .as_ref()
            .map(|admissions| admissions.maintenance.clone().try_acquire_owned())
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
            ControllerPhase::Unmanaged
            | ControllerPhase::Starting
            | ControllerPhase::StartingWithIssue { .. }
            | ControllerPhase::AwaitingController { .. }
            | ControllerPhase::Stopping => (phase.status(), None, None),
        }
    }

    #[must_use]
    pub fn unmanaged() -> Self {
        Self {
            group: None,
            assignment: Arc::default(),
            admissions: None,
            pairing_issuer: None,
            phase: Arc::new(Mutex::new(ControllerPhase::Unmanaged)),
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
        if !available && let Some(recording) = recording {
            recording.mark_controller_interruption();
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
    }
}

pub struct ControllerWorker(JoinHandle<()>);

impl ControllerWorker {
    pub fn join(self) -> anyhow::Result<()> {
        self.0
            .join()
            .map_err(|_| anyhow::anyhow!("Controller worker failed"))
    }
}

#[derive(Clone)]
pub struct RemoteControllerListener {
    pub address: std::net::SocketAddr,
    pub credential: uuid::Uuid,
    pub identity: tonic::transport::Identity,
    pub usb_serials: BTreeMap<String, String>,
    pub(crate) paired_so101: bool,
    pub(crate) pairing: Option<PairingSource>,
    pub pairing_issuer: Option<PairingIssuer>,
    pub trace_directories: BTreeMap<String, std::path::PathBuf>,
    pub trace_archive: Option<recordings::TraceArchive>,
    // INVARIANT: One channel per controller survives configuration rebuilds, so the
    // board the controller last reported outlives each listener.
    pub reported_board: Arc<tokio::sync::watch::Sender<Option<hebbian_contracts::BoardSerial>>>,
}

pub(crate) struct BoundControllerListener {
    listener: std::net::TcpListener,
    server: tonic::transport::Server,
    ingress: crate::controller_grpc::ControllerIngress,
    accepted: mpsc::Receiver<crate::controller_grpc::ServerConnection>,
    configuration_id: uuid::Uuid,
    pairing_issuer: Option<PairingIssuer>,
    connection_file: Option<(tempfile::TempPath, std::fs::File)>,
}

pub(crate) fn bind_controller_listener(
    deployment: crate::run::ControllerDeployment,
    activation: Option<crate::controller_grpc::ControllerActivation>,
    control_groups: Vec<(String, std::path::PathBuf)>,
    names: std::collections::BTreeSet<String>,
) -> anyhow::Result<BoundControllerListener> {
    use crate::controller_grpc::{ControllerAssignment, ControllerIngress};
    use tonic::transport::{Server, ServerTlsConfig};

    use crate::run::ControllerDeployment;
    let address = match &deployment {
        ControllerDeployment::Local { .. } => std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        ControllerDeployment::Remote(configuration) => configuration.address,
    };
    let listener = std::net::TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    let mut server = Server::builder();
    let mut connection_file = None;
    let (ingress, accepted, configuration_id, pairing_issuer) = match deployment {
        ControllerDeployment::Local { path, plant } => {
            let configuration_id =
                crate::controller_bootstrap::local_configuration_id(&control_groups)?;
            let credential = uuid::Uuid::new_v4();
            let (ingress, accepted) = ControllerIngress::new(
                credential.to_string(),
                ControllerAssignment::SharedFiles { configuration_id },
                names,
            );
            connection_file = Some(
                SharedAssignment {
                    plant,
                    control_groups,
                }
                .publish(&path, listener.local_addr()?, credential)?,
            );
            (ingress, accepted, configuration_id, None)
        }
        ControllerDeployment::Remote(configuration) => {
            server = server.tls_config(ServerTlsConfig::new().identity(configuration.identity))?;
            let published = crate::controller_bootstrap::PublishedConfiguration::load(
                control_groups,
                &configuration.usb_serials,
                configuration.paired_so101,
            )?;
            let configuration_id = published.id;
            let published = match &activation {
                Some(activation) => published.activate(activation.revision),
                None => published,
            };
            let (ingress, accepted) = ControllerIngress::new(
                configuration.credential.to_string(),
                ControllerAssignment::Provisioned(published),
                names,
            );
            let ingress = ingress
                .with_pairing(configuration.pairing)
                .with_trace_directories(
                    configuration.trace_directories,
                    configuration.trace_archive,
                )
                .with_reported_board(configuration.reported_board);
            (
                ingress,
                accepted,
                configuration_id,
                configuration.pairing_issuer,
            )
        }
    };
    Ok(BoundControllerListener {
        listener,
        server,
        ingress: ingress.with_activation(activation),
        accepted,
        configuration_id,
        pairing_issuer,
        connection_file,
    })
}

pub(crate) fn listen(
    group: Arc<str>,
    bound: BoundControllerListener,
    mut session: ServerSession,
    links: BTreeMap<String, Arc<Link>>,
    motion_authority: Arc<MotionAuthority>,
    shutdown: Arc<AtomicBool>,
) -> anyhow::Result<(ControllerSupervisor, ControllerWorker)> {
    use hebbian_rua_controller_cloud::wire::controller_link_server::ControllerLinkServer;
    use tokio_stream::wrappers::TcpListenerStream;

    let BoundControllerListener {
        listener,
        mut server,
        ingress,
        accepted,
        configuration_id,
        pairing_issuer,
        connection_file,
    } = bound;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = {
        let _runtime_context = runtime.enter();
        tokio::net::TcpListener::from_std(listener)?
    };
    let supervisor = ControllerSupervisor {
        group: Some(group),
        assignment: Arc::default(),
        admissions: Some(ingress.admissions.clone()),
        pairing_issuer,
        phase: Arc::new(Mutex::new(ControllerPhase::AwaitingController {
            reason: WAITING_FOR_ASSIGNED_CONTROLLER.into(),
        })),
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
                tracing::error!(%error, "Controller listener stopped");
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
            worker.set_phase(ControllerPhase::AwaitingController { reason });
        }
        listener.abort();
        drop(connection_file);
    });
    Ok((supervisor, ControllerWorker(thread)))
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

    Router::new()
        .route("/controllers", get(statuses))
        .route("/controllers/{group}", get(group_status))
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
    fn maintenance_accepts_a_controller_after_it_disconnects() {
        let attachment = Arc::new(tokio::sync::Semaphore::new(1));
        let supervisor = ControllerSupervisor {
            admissions: Some(crate::controller_grpc::ControllerAdmissions {
                maintenance: Arc::new(tokio::sync::Semaphore::new(1)),
                attachment: Arc::clone(&attachment),
            }),
            ..ControllerSupervisor::unmanaged()
        };
        supervisor.set_phase(ControllerPhase::AwaitingController {
            reason: WAITING_FOR_ASSIGNED_CONTROLLER.into(),
        });
        assert!(supervisor.awaiting_connection());

        supervisor.set_phase(ControllerPhase::AwaitingController {
            reason: "Controller connection ended".into(),
        });
        let pending_attachment = attachment.try_acquire().unwrap();
        assert!(!supervisor.awaiting_connection());
        drop(pending_attachment);
        assert!(supervisor.awaiting_connection());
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
}
