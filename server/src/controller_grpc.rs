use hebbian_rua_controller::controller_transport::ControllerInstanceId;
use hebbian_rua_controller_cloud::wire;
use hebbian_rua_controller_cloud::{GrpcConnection, HANDSHAKE_TIMEOUT, authenticated_request};
use hebbian_rua_core::runtime::{AssignmentCheck, confirm_assignment};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use wire::controller_link_client::ControllerLinkClient;
use wire::controller_link_server::ControllerLink;
use wire::{ControllerFrame, ServerFrame, controller_frame};
pub type ServerConnection = GrpcConnection<ControllerFrame, ServerFrame>;

pub(crate) enum ControllerAssignment {
    SharedFiles { configuration_id: uuid::Uuid },
    Provisioned(PublishedConfiguration),
}

use crate::controller_bootstrap::PublishedConfiguration;
use crate::controller_pairing::PairingSource;

#[derive(Clone)]
pub struct ControllerActivation {
    pub revision: u64,
    pub check: AssignmentCheck,
    pub published: tokio::sync::watch::Receiver<bool>,
}

pub struct ControllerIngress {
    credential: String,
    assignment: ControllerAssignment,
    activation: Option<ControllerActivation>,
    control_groups: std::collections::BTreeSet<String>,
    accepted: std::sync::mpsc::SyncSender<ServerConnection>,
    pub(crate) admissions: ControllerAdmissions,
    pairing: Option<PairingSource>,
    trace_directories: std::collections::BTreeMap<String, std::path::PathBuf>,
    trace_uploads: Semaphore,
    trace_archive: Option<recordings::TraceArchive>,
    reported_board: Option<Arc<tokio::sync::watch::Sender<Option<hebbian_contracts::BoardSerial>>>>,
}

#[derive(Clone)]
pub(crate) struct ControllerAdmissions {
    pub(crate) maintenance: Arc<Semaphore>,
    pub(crate) attachment: Arc<Semaphore>,
}

impl ControllerIngress {
    #[must_use]
    pub(crate) fn new(
        credential: String,
        assignment: ControllerAssignment,
        control_groups: std::collections::BTreeSet<String>,
    ) -> (Self, std::sync::mpsc::Receiver<ServerConnection>) {
        let (sender, accepted) = std::sync::mpsc::sync_channel(1);
        (
            Self {
                credential,
                assignment,
                activation: None,
                control_groups,
                accepted: sender,
                admissions: ControllerAdmissions {
                    maintenance: Arc::new(Semaphore::new(1)),
                    attachment: Arc::new(Semaphore::new(1)),
                },
                pairing: None,
                trace_directories: std::collections::BTreeMap::new(),
                trace_uploads: Semaphore::new(1),
                trace_archive: None,
                reported_board: None,
            },
            accepted,
        )
    }

    pub(crate) fn with_reported_board(
        mut self,
        reported_board: Arc<tokio::sync::watch::Sender<Option<hebbian_contracts::BoardSerial>>>,
    ) -> Self {
        self.reported_board = Some(reported_board);
        self
    }
    pub(crate) fn with_pairing(mut self, pairing: Option<PairingSource>) -> Self {
        self.pairing = pairing;
        self
    }

    pub(crate) fn with_activation(mut self, activation: Option<ControllerActivation>) -> Self {
        self.activation = activation;
        self
    }

    async fn require_assignment(&self) -> Result<(), Status> {
        if let Some(activation) = &self.activation {
            // INVARIANT: The port is bound before history and media are ready.
            // Wait asynchronously for this installation, then recheck authority.
            let mut published = activation.published.clone();
            published
                .wait_for(|visible| *visible)
                .await
                .map_err(|_| Status::unavailable("Controller activation was cancelled"))?;
            confirm_assignment(&activation.check)
                .await
                .map_err(Status::unavailable)?;
        }
        Ok(())
    }

    pub(crate) fn with_trace_directories(
        mut self,
        directories: std::collections::BTreeMap<String, std::path::PathBuf>,
        archive: Option<recordings::TraceArchive>,
    ) -> Self {
        self.trace_directories = directories;
        self.trace_archive = archive;
        self
    }

    fn authenticate(&self, metadata: &tonic::metadata::MetadataMap) -> Result<(), Status> {
        let bearer = metadata
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        if bearer != Some(self.credential.as_str()) {
            return Err(Status::unauthenticated("Invalid controller credential"));
        }
        Ok(())
    }
}

#[tonic::async_trait]
impl ControllerLink for ControllerIngress {
    type AttachStream = ReceiverStream<Result<ServerFrame, Status>>;

    async fn upload_trace(
        &self,
        request: Request<Streaming<wire::TraceUploadFrame>>,
    ) -> Result<Response<wire::TraceUploadReceipt>, Status> {
        self.authenticate(request.metadata())?;
        let _upload = self.trace_uploads.try_acquire().map_err(|_| {
            Status::resource_exhausted("This controller group already has a trace upload")
        })?;
        let receipt = tokio::time::timeout(
            Duration::from_secs(60),
            crate::controller_trace_upload::receive(
                request.into_inner(),
                &self.trace_directories,
                self.trace_archive.as_ref(),
            ),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("Controller trace upload timed out"))??;
        Ok(Response::new(receipt))
    }

    async fn redeem_pairing_code(
        &self,
        request: Request<wire::PairingRequest>,
    ) -> Result<Response<wire::PairingResponse>, Status> {
        let pairing = self.pairing.clone().ok_or_else(|| {
            Status::failed_precondition("Pairing is not configured for this controller group")
        })?;
        let code = uuid::Uuid::parse_str(&request.into_inner().code)
            .map_err(|_| Status::unauthenticated("Invalid, expired, or used pairing code"))?;
        self.require_assignment().await?;
        let redeemed = tokio::task::spawn_blocking(move || pairing.redeem(code))
            .await
            .map_err(|_| Status::internal("Pairing service stopped"))?
            .map_err(|error| {
                tracing::warn!(error = %format_args!("{error:#}"), "Cannot read controller pairing configuration");
                Status::internal("Pairing service is unavailable")
            })?;
        if !redeemed {
            return Err(Status::unauthenticated(
                "Invalid, expired, or used pairing code",
            ));
        }
        Ok(Response::new(wire::PairingResponse {
            credential: self.credential.clone(),
        }))
    }

    async fn get_configuration(
        &self,
        request: Request<wire::ConfigurationRequest>,
    ) -> Result<Response<wire::ControllerConfiguration>, Status> {
        self.authenticate(request.metadata())?;
        self.require_assignment().await?;
        match &self.assignment {
            ControllerAssignment::Provisioned(configuration) => {
                Ok(Response::new(configuration.manifest.clone()))
            }
            ControllerAssignment::SharedFiles { .. } => Err(Status::failed_precondition(
                "This listener does not provision controllers",
            )),
        }
    }

    async fn get_model(
        &self,
        request: Request<wire::ModelRequest>,
    ) -> Result<Response<wire::ControllerModel>, Status> {
        self.authenticate(request.metadata())?;
        let digest = request.into_inner().digest;
        if digest.len() != 32 {
            return Err(Status::invalid_argument("Invalid controller model digest"));
        }
        self.require_assignment().await?;
        match &self.assignment {
            ControllerAssignment::Provisioned(configuration) => configuration
                .model(&digest)
                .map(Response::new)
                .ok_or_else(|| Status::not_found("Model is unavailable for this controller")),
            ControllerAssignment::SharedFiles { .. } => Err(Status::failed_precondition(
                "This listener does not provision controllers",
            )),
        }
    }

    async fn attach(
        &self,
        request: Request<Streaming<ControllerFrame>>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        self.authenticate(request.metadata())?;
        let mut incoming = request.into_inner();
        let hello = tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming.message())
            .await
            .map_err(|_| Status::deadline_exceeded("Waiting for controller hello"))??
            .and_then(|frame| frame.message);
        let Some(controller_frame::Message::Hello(hello)) = hello else {
            return Err(Status::invalid_argument("Expected controller hello"));
        };
        let instance = ControllerInstanceId(
            hello
                .instance_id
                .try_into()
                .map_err(|_| Status::invalid_argument("Invalid controller instance ID"))?,
        );
        let expected_configuration_id = match &self.assignment {
            ControllerAssignment::SharedFiles { configuration_id } => *configuration_id,
            ControllerAssignment::Provisioned(configuration) => configuration.attachment_id,
        };
        // WHY: A handoff can change the control group list while a client is downloading its
        // configuration. Treat a stale download as retryable before checking membership.
        let configuration_id = uuid::Uuid::from_slice(&hello.configuration_id)
            .map_err(|_| Status::invalid_argument("Expected a controller configuration ID"))?;
        if configuration_id != expected_configuration_id {
            return Err(Status::aborted(
                "Controller configuration changed; reload the assigned configuration",
            ));
        }
        if !hello.control_groups.iter().eq(self.control_groups.iter()) {
            return Err(Status::permission_denied(
                "Controller identity or control group assignment mismatch",
            ));
        }
        self.require_assignment().await?;
        // INVARIANT: Serialize publication of a new session with the operator's idle check.
        let _admission = self
            .admissions
            .maintenance
            .try_acquire()
            .map_err(|_| Status::unavailable("Controller configuration is changing"))?;
        let attachment = Arc::clone(&self.admissions.attachment)
            .try_acquire_owned()
            .map_err(|_| Status::already_exists("Controller already attached"))?;
        if let Some(reported_board) = &self.reported_board {
            // WHY: An unreadable serial is not a different board, so it keeps the last one.
            if let Some(board) = hello
                .board_serial
                .as_deref()
                .and_then(crate::host_identity::parse_board_serial)
            {
                reported_board.send_if_modified(|current| {
                    let changed = current.as_ref() != Some(&board);
                    *current = Some(board);
                    changed
                });
            }
        }
        let (mut connection, stream) = GrpcConnection::accept(incoming, instance);
        connection.retain_attachment(attachment);
        self.accepted
            .try_send(connection)
            .map_err(|_| Status::unavailable("Controller supervisor stopped"))?;
        Ok(Response::new(stream))
    }
}

pub async fn upload_controller_trace(
    endpoint: tonic::transport::Endpoint,
    credential: &str,
    control_group: &str,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt as _;
    use wire::trace_upload_frame::Message;

    let mut file = tokio::fs::File::open(path).await?;
    let size_bytes = file.metadata().await?.len();
    let mut client =
        ControllerLinkClient::connect(endpoint.connect_timeout(HANDSHAKE_TIMEOUT)).await?;
    let (sender, frames) = mpsc::channel(2);
    let mut request = authenticated_request(ReceiverStream::new(frames), credential)?;
    request.set_timeout(Duration::from_secs(50));
    let format = recordings::TraceFormat::inspect(path).await?;
    let send_frames = async move {
        let header = wire::TraceUploadHeader {
            control_group: control_group.to_owned(),
            size_bytes,
        };
        let metadata = match format {
            recordings::TraceFormat::LegacyJsonLines => Message::Header(header),
            recordings::TraceFormat::Mcap => Message::McapHeader(header),
        };
        sender
            .send(wire::TraceUploadFrame {
                message: Some(metadata),
            })
            .await?;
        let mut digest = Sha256::new();
        let mut buffer = vec![0; crate::controller_trace_upload::MAX_CHUNK_BYTES];
        loop {
            let count = file.read(&mut buffer).await?;
            if count == 0 {
                return Ok::<_, anyhow::Error>(hex::encode(digest.finalize()));
            }
            digest.update(&buffer[..count]);
            sender
                .send(wire::TraceUploadFrame {
                    message: Some(Message::Chunk(buffer[..count].to_vec())),
                })
                .await?;
        }
    };
    let (response, digest) = tokio::time::timeout(Duration::from_secs(50), async {
        tokio::join!(client.upload_trace(request), send_frames)
    })
    .await?;
    anyhow::ensure!(
        response?.into_inner().sha256 == digest?,
        "Controller trace receipt did not match the transmitted file"
    );
    Ok(())
}

pub async fn ship_controller_traces(
    endpoint: &tonic::transport::Endpoint,
    credential: &str,
    directories: &[(String, std::path::PathBuf)],
) {
    for (control_group, directory) in directories {
        if let Err(error) = ship_control_group(endpoint, credential, control_group, directory).await
        {
            tracing::debug!(%control_group, %error, "Controller trace remains queued locally");
        }
    }
}

async fn ship_control_group(
    endpoint: &tonic::transport::Endpoint,
    credential: &str,
    control_group: &str,
    directory: &std::path::Path,
) -> anyhow::Result<()> {
    let mut traces = completed_traces(directory).await?;
    traces.sort_unstable_by_key(|trace| trace.timestamp);
    for trace in traces {
        upload_controller_trace(endpoint.clone(), credential, control_group, &trace.path).await?;
        tokio::fs::remove_file(&trace.path).await?;
    }
    Ok(())
}

struct CompletedTrace {
    timestamp: u128,
    path: std::path::PathBuf,
    metadata: std::fs::Metadata,
}

async fn completed_traces(directory: &std::path::Path) -> std::io::Result<Vec<CompletedTrace>> {
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut traces = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(timestamp) = name
            .to_str()
            .and_then(recordings::TraceFormat::timestamp)
            .and_then(|timestamp| timestamp.parse::<u128>().ok())
        else {
            continue;
        };
        // WHY: A successful upload can remove the segment during a scrape.
        let metadata = match entry.metadata().await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_file() && metadata.len() > 0 {
            traces.push(CompletedTrace {
                timestamp,
                path: entry.path(),
                metadata,
            });
        }
    }
    Ok(traces)
}

pub(crate) async fn trace_backlog(
    directories: &[(String, std::path::PathBuf)],
) -> std::io::Result<(u64, Duration)> {
    let mut bytes = 0;
    let mut oldest = Duration::ZERO;
    for (_, directory) in directories {
        for trace in completed_traces(directory).await? {
            bytes += trace.metadata.len();
            oldest = oldest.max(trace.metadata.modified()?.elapsed().unwrap_or_default());
        }
    }
    Ok((bytes, oldest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_rua_controller::controller_transport::ControllerConnection;
    use hebbian_rua_controller_cloud::{
        CONFIGURATION_LIMIT, connect_controller, fetch_controller_manifest, fetch_controller_model,
    };
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::{Endpoint, Server};
    use wire::controller_link_server::ControllerLinkServer;

    fn test_configuration(
        control_group: &str,
        directory: &std::path::Path,
    ) -> anyhow::Result<PublishedConfiguration> {
        use crate::profile::{JointLimitSource, controller_config_input, load_robot_profile};
        let profiles = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots");
        let profile = load_robot_profile(&profiles, "so101-sim-only-no-real-arm")?;
        let config =
            controller_config_input(&profile, control_group, JointLimitSource::Urdf, None)?;
        let config_path = directory.join("arm.json");
        std::fs::write(&config_path, serde_json::to_vec(&config)?)?;
        PublishedConfiguration::load(
            vec![(control_group.to_owned(), config_path)],
            &std::collections::BTreeMap::new(),
            false,
        )
    }

    #[test]
    fn configuration_id_tracks_the_assigned_content() -> anyhow::Result<()> {
        let first_directory = tempfile::tempdir()?;
        let second_directory = tempfile::tempdir()?;
        let first = test_configuration("arm", first_directory.path())?;
        let same = test_configuration("arm", second_directory.path())?;
        assert_eq!(first.id, same.id);
        let local_id = crate::controller_bootstrap::local_configuration_id(&[(
            "arm".into(),
            first_directory.path().join("arm.json"),
        )])?;
        assert_eq!(first.id, local_id);

        let config_path = second_directory.path().join("arm.json");
        let assigned = PublishedConfiguration::load(
            vec![("arm".into(), config_path)],
            &[("arm".into(), "assigned-usb-serial".into())].into(),
            false,
        )?;
        assert_ne!(first.id, assigned.id);
        Ok(())
    }

    #[test]
    fn local_identity_does_not_limit_transfer_size_or_mesh_paths() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        test_configuration("arm", directory.path())?;
        let config_path = directory.path().join("arm.json");
        let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
        let model_dir = directory.path().join("model");
        std::fs::create_dir(&model_dir)?;
        let model_path = model_dir.join("robot.urdf");
        std::fs::write(
            &model_path,
            r#"<robot name="robot"><link name="base"><visual><geometry>
                <mesh filename="../mesh.stl"/></geometry></visual></link></robot>"#,
        )?;
        std::fs::File::create(directory.path().join("mesh.stl"))?.set_len(33 * 1024 * 1024)?;
        config["urdf"] = serde_json::to_value(model_path)?;
        std::fs::write(&config_path, serde_json::to_vec(&config)?)?;
        let control_groups = vec![("arm".into(), config_path)];
        crate::controller_bootstrap::local_configuration_id(&control_groups)?;
        let error =
            PublishedConfiguration::load(control_groups, &std::collections::BTreeMap::new(), false)
                .err()
                .expect("remote transfer rejects the external mesh");
        assert!(format!("{error:#}").contains("Invalid relative controller asset path"));
        Ok(())
    }

    async fn assert_assigned_configuration(
        endpoint: &Endpoint,
        credential: &str,
        control_group: &str,
        configuration_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        let refusal = fetch_controller_manifest(
            hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
            "other credential",
            CONFIGURATION_LIMIT,
        )
        .await;
        assert_eq!(
            refusal
                .err()
                .and_then(|error| error.downcast::<Status>().ok())
                .map(|status| status.code()),
            Some(tonic::Code::Unauthenticated),
        );
        let assigned = fetch_controller_manifest(
            hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
            credential,
            CONFIGURATION_LIMIT,
        )
        .await?;
        assert_eq!(assigned.configuration_id, configuration_id.as_bytes());
        assert_eq!(assigned.control_groups.len(), 1);
        assert_eq!(assigned.control_groups[0].name, control_group);
        let packaged: hebbian_rua_controller::config::ControllerConfigInput =
            serde_json::from_slice(&assigned.control_groups[0].config_json)?;
        assert_eq!(packaged.urdf, "model.urdf");
        let digest = assigned.control_groups[0].expected_model_digest()?;
        let model = fetch_controller_model(
            hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
            credential,
            &digest,
            CONFIGURATION_LIMIT,
        )
        .await?;
        assert_eq!(model.digest(), digest);
        let refused = fetch_controller_model(
            hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
            credential,
            &[0; 32],
            CONFIGURATION_LIMIT,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.downcast::<Status>()?.code(), tonic::Code::NotFound);
        let refused = fetch_controller_model(
            hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
            "other credential",
            &digest,
            CONFIGURATION_LIMIT,
        )
        .await
        .unwrap_err();
        assert_eq!(
            refused.downcast::<Status>()?.code(),
            tonic::Code::Unauthenticated
        );

        assert!(model.assets.iter().any(|asset| {
            std::path::Path::new(&asset.path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("stl"))
        }));
        Ok(())
    }

    #[tokio::test]
    async fn trace_uploads_are_scoped_and_only_complete_segments_are_published()
    -> anyhow::Result<()> {
        use wire::trace_upload_frame::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let endpoint = Endpoint::from_shared(format!("http://{address}"))?;
        let credential = uuid::Uuid::new_v4().to_string();
        let directory = tempfile::tempdir()?;
        let (ingress, _accepted) = ControllerIngress::new(
            credential.clone(),
            ControllerAssignment::SharedFiles {
                configuration_id: uuid::Uuid::new_v4(),
            },
            ["arm".to_owned()].into(),
        );
        let ingress = ingress.with_trace_directories(
            [("arm".into(), directory.path().to_path_buf())].into(),
            None,
        );
        let server = tokio::spawn(
            Server::builder()
                .add_service(ControllerLinkServer::new(ingress))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let mut client = ControllerLinkClient::connect(endpoint).await?;
        let bytes = b"{\"cycle\":1}\n";
        let upload = |control_group: &str, size_bytes| {
            tokio_stream::iter([
                wire::TraceUploadFrame {
                    message: Some(Message::Header(wire::TraceUploadHeader {
                        control_group: control_group.into(),
                        size_bytes,
                    })),
                },
                wire::TraceUploadFrame {
                    message: Some(Message::Chunk(bytes.to_vec())),
                },
            ])
        };
        let size = bytes.len() as u64;
        for (control_group, size, token, expected) in [
            (
                "arm",
                size,
                "wrong credential",
                tonic::Code::Unauthenticated,
            ),
            ("other", size, &credential, tonic::Code::PermissionDenied),
            ("arm", size + 1, &credential, tonic::Code::InvalidArgument),
        ] {
            let result = client
                .upload_trace(authenticated_request(upload(control_group, size), token)?)
                .await;
            assert_eq!(result.unwrap_err().code(), expected);
            assert_eq!(std::fs::read_dir(directory.path())?.count(), 0);
        }
        for _ in 0..2 {
            let result = client
                .upload_trace(authenticated_request(upload("arm", size), &credential)?)
                .await?
                .into_inner();
            let path = directory
                .path()
                .join(format!("controller-{}-trace.jsonl", result.sha256));
            assert_eq!(std::fs::read(path)?, bytes);
            assert_eq!(std::fs::read_dir(directory.path())?.count(), 1);
        }
        let controller = tempfile::tempdir()?;
        let trace = controller.path().join("controller-1-trace.jsonl");
        let pending = controller.path().join(".controller-2-trace.jsonl.partial");
        std::fs::write(&trace, bytes)?;
        std::fs::write(&pending, bytes)?;
        let endpoint = Endpoint::from_shared(format!("http://{address}"))?;
        let spool = [("arm".into(), controller.path().to_owned())];
        ship_controller_traces(&endpoint, "invalid credential", &spool).await;
        assert!(trace.exists());
        assert_eq!(trace_backlog(&spool).await?.0, size);
        ship_controller_traces(&endpoint, &credential, &spool).await;
        assert!(!trace.exists());
        assert_eq!(trace_backlog(&spool).await?, (0, Duration::ZERO));
        assert!(pending.exists());
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 1);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn acknowledged_archived_traces_are_readable_without_a_local_copy() -> anyhow::Result<()>
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = Endpoint::from_shared(format!("http://{}", listener.local_addr()?))?;
        let credential = uuid::Uuid::new_v4().to_string();
        let directory = tempfile::tempdir()?;
        let controller = tempfile::tempdir()?;
        let path = controller.path().join("controller-123-trace.mcap");
        let mut writer = mcap::Writer::new(std::io::Cursor::new(Vec::new()))?;
        let channel_id = writer.add_channel(
            0,
            "/arm/motor_cycles",
            "json",
            &std::collections::BTreeMap::new(),
        )?;
        writer.write_to_known_channel(
            &mcap::records::MessageHeader {
                channel_id,
                sequence: 0,
                log_time: 100,
                publish_time: 100,
            },
            br#"{"cycle":1,"capturedUnixNano":"100"}"#,
        )?;
        writer.finish()?;
        let bytes = writer.into_inner().into_inner();
        std::fs::write(&path, &bytes[..bytes.len() - 1])?;
        let store = Arc::new(object_store::memory::InMemory::new());
        let archive = recordings::RecordingArchive::new(store.clone(), "staging/left")?.traces();
        let other = recordings::RecordingArchive::new(store, "staging/right")?.traces();
        let (ingress, _accepted) = ControllerIngress::new(
            credential.clone(),
            ControllerAssignment::SharedFiles {
                configuration_id: uuid::Uuid::new_v4(),
            },
            ["arm".to_owned()].into(),
        );
        let ingress = ingress.with_trace_directories(
            [("arm".into(), directory.path().to_path_buf())].into(),
            Some(archive.clone()),
        );
        let server = tokio::spawn(
            Server::builder()
                .add_service(ControllerLinkServer::new(ingress))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        assert!(archive.files().await?.is_empty());
        assert!(
            upload_controller_trace(endpoint.clone(), &credential, "arm", &path)
                .await
                .is_err()
        );
        assert!(archive.files().await?.is_empty());
        std::fs::write(&path, &bytes)?;
        upload_controller_trace(endpoint, &credential, "arm", &path).await?;
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 0);
        let files = archive.files().await?;
        assert_eq!(files.len(), 1);
        assert_eq!(
            archive.download(&files[0].id).await?.bytes().await?,
            bytes.as_slice()
        );
        assert!(matches!(
            other.download(&files[0].id).await,
            Err(recordings::Error::NotFound)
        ));
        let scope = hebbian_rua_core::server_api::HttpScope::new(
            hebbian_rua_core::runtime::JobRuntime::new(
                &tokio::runtime::Handle::current(),
                Arc::default(),
            ),
            vec![],
            Arc::new(crate::run_telemetry::LiveRunStore::default()),
        );
        scope.attach_trace_archive(archive);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/traces", listener.local_addr()?);
        let http = tokio::spawn(async move { axum::serve(listener, scope.routes()).await });
        let listed = reqwest::get(&url)
            .await?
            .error_for_status()?
            .json::<Vec<hebbian_contracts::TraceFile>>()
            .await?;
        assert_eq!(listed[0].id, files[0].id);
        let download = reqwest::get(format!("{url}/{}", listed[0].id))
            .await?
            .error_for_status()?;
        assert_eq!(
            download.headers()[reqwest::header::CONTENT_TYPE],
            "application/mcap"
        );
        assert_eq!(download.bytes().await?, bytes);
        http.abort();
        server.abort();
        Ok(())
    }

    async fn assert_invalid_attachments(
        endpoint: &Endpoint,
        credential: &str,
        control_group: &str,
        configuration_id: uuid::Uuid,
        old_attachment: uuid::Uuid,
        accepted: &std::sync::mpsc::Receiver<ServerConnection>,
    ) {
        let instance = ControllerInstanceId([1; 16]);
        let cases = [
            (
                credential,
                control_group.to_owned(),
                old_attachment,
                tonic::Code::Aborted,
            ),
            (
                credential,
                "retired_control_group".into(),
                old_attachment,
                tonic::Code::Aborted,
            ),
            (
                "other credential",
                control_group.to_owned(),
                configuration_id,
                tonic::Code::Unauthenticated,
            ),
            (
                credential,
                "other_control_group".into(),
                configuration_id,
                tonic::Code::PermissionDenied,
            ),
            (
                credential,
                control_group.to_owned(),
                uuid::Uuid::new_v4(),
                tonic::Code::Aborted,
            ),
        ];
        for (credential, control_group, configuration_id, expected) in cases {
            let refused = connect_controller(
                endpoint.clone(),
                credential,
                instance,
                vec![control_group],
                configuration_id,
            )
            .await;
            assert_eq!(
                refused
                    .err()
                    .and_then(|error| error.downcast::<Status>().ok())
                    .map(|status| status.code()),
                Some(expected)
            );
            assert!(matches!(
                accepted.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test]
    async fn a_listener_only_accepts_its_assigned_controller() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = Endpoint::from_shared(format!("http://{}", listener.local_addr()?))?;
        let control_group = String::from("arm");
        let credential = uuid::Uuid::new_v4().to_string();
        let temporary = tempfile::tempdir()?;
        let configuration = test_configuration(&control_group, temporary.path())?.activate(1);
        let old_attachment = configuration.attachment_id;
        let configuration = configuration.activate(3);
        let configuration_id = configuration.attachment_id;
        let (ingress, accepted) = ControllerIngress::new(
            credential.clone(),
            ControllerAssignment::Provisioned(configuration),
            [control_group.clone()].into(),
        );
        tokio::spawn(
            Server::builder()
                .add_service(ControllerLinkServer::new(ingress))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        assert_assigned_configuration(&endpoint, &credential, &control_group, configuration_id)
            .await?;
        let instance = ControllerInstanceId([1; 16]);
        assert_invalid_attachments(
            &endpoint,
            &credential,
            &control_group,
            configuration_id,
            old_attachment,
            &accepted,
        )
        .await;
        let controller = connect_controller(
            endpoint.clone(),
            &credential,
            instance,
            vec![control_group.clone()],
            configuration_id,
        )
        .await?;
        let session = accepted.try_recv()?;
        assert_eq!(session.instance(), instance);

        let replacement = ControllerInstanceId([2; 16]);
        let refused = connect_controller(
            endpoint.clone(),
            &credential,
            replacement,
            vec![control_group.clone()],
            configuration_id,
        )
        .await;
        assert_eq!(
            refused
                .err()
                .and_then(|error| error.downcast::<Status>().ok())
                .map(|status| status.code()),
            Some(tonic::Code::AlreadyExists)
        );
        session.close()?;
        drop(session);
        drop(controller);
        let _replacement = connect_controller(
            endpoint,
            &credential,
            replacement,
            vec![control_group],
            configuration_id,
        )
        .await?;
        assert_eq!(accepted.try_recv()?.instance(), replacement);
        Ok(())
    }

    #[tokio::test]
    async fn portable_controller_serves_feedback_and_commands_over_grpc() -> anyhow::Result<()> {
        use hebbian_contracts::{Command, ControlGroupMode, Event};
        use hebbian_rua_controller::{
            config::ControllerConfig,
            controller_session::run_control_group_session,
            controller_transport::{
                ControllerAnswer, ControllerMessage, ControllerRequest, ControllerRequestId,
            },
            plant::NoPhysicsStandIn,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = Endpoint::from_shared(format!("http://{}", listener.local_addr()?))?;
        let control_group_name = String::from("arm");
        let credential = uuid::Uuid::new_v4().to_string();
        let temporary = tempfile::tempdir()?;
        let configuration = test_configuration(&control_group_name, temporary.path())?;
        let configuration_id = configuration.id;
        let instance = ControllerInstanceId([3; 16]);
        let (ingress, accepted) = ControllerIngress::new(
            credential.clone(),
            ControllerAssignment::Provisioned(configuration),
            [control_group_name.clone()].into(),
        );
        let server = tokio::spawn(
            Server::builder()
                .add_service(ControllerLinkServer::new(ingress))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let socket = connect_controller(
            endpoint,
            &credential,
            instance,
            vec![control_group_name.clone()],
            configuration_id,
        )
        .await?;
        let mut remote = accepted.try_recv()?;
        let cancel = remote.duplicate()?;
        let controller = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let config = ControllerConfig::parse(include_str!(
                "../../server-core/tests/support/two_joint_config.json"
            ))?;
            let plant = NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02);
            run_control_group_session(socket, instance, control_group_name, config, plant)
        });
        let exchange = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            assert!(matches!(
                remote.receive_message(instance)?,
                ControllerMessage::Ready(None)
            ));
            let request_id = ControllerRequestId(1);
            remote.send_message(
                instance,
                &ControllerMessage::Request {
                    request_id,
                    control_group: "arm".into(),
                    request: ControllerRequest::Submit {
                        command: Box::new(Command::Enable),
                        fencing_token: 0,
                        trace_context: None,
                    },
                },
            )?;
            let mut submitted = false;
            let mut holding = false;
            while !submitted || !holding {
                match remote.receive_message(instance)? {
                    ControllerMessage::Answer {
                        request_id: id,
                        answer: ControllerAnswer::Submitted(_),
                    } if id == request_id => submitted = true,
                    ControllerMessage::Event(event) => {
                        holding |= matches!(
                            *event.event, Event::State(sample) if sample.mode == ControlGroupMode::Holding
                        );
                    }
                    ControllerMessage::Ready(_)
                    | ControllerMessage::Activated(_)
                    | ControllerMessage::Shutdown
                    | ControllerMessage::Request { .. }
                    | ControllerMessage::Answer { .. } => {}
                }
            }
            remote.send_message(instance, &ControllerMessage::Shutdown)?;
            Ok(())
        });
        let result = tokio::time::timeout(Duration::from_secs(10), exchange).await;
        if !matches!(&result, Ok(Ok(Ok(())))) {
            cancel.close()?;
        }
        tokio::time::timeout(Duration::from_secs(10), controller).await???;
        server.abort();
        result???;
        Ok(())
    }
}
