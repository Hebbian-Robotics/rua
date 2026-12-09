#[allow(
    clippy::default_trait_access,
    clippy::doc_markdown,
    clippy::excessive_nesting,
    clippy::too_many_lines,
    reason = "Tonic generates this module from the controller Protobuf schema."
)]
pub mod wire {
    tonic::include_proto!("rua.controller.v1");
}

use std::{error::Error, io};

use hebbian_rua_core::controller_transport::{
    ControllerEvent, ControllerMessage, ControllerRequestId,
};
use serde::{Serialize, de::DeserializeOwned};

use wire::{ControllerFrame, ServerFrame, controller_frame, server_frame};

fn encode_payload(payload: &impl Serialize) -> io::Result<Vec<u8>> {
    serde_json::to_vec(payload).map_err(io::Error::other)
}

fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> io::Result<T> {
    serde_json::from_slice(payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn unexpected_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Unexpected controller frame")
}

impl TryFrom<ControllerMessage> for ControllerFrame {
    type Error = io::Error;

    fn try_from(message: ControllerMessage) -> io::Result<Self> {
        use controller_frame::Message;
        let message = match message {
            ControllerMessage::Ready => Message::Ready(wire::Ready {}),
            ControllerMessage::Answer { request_id, answer } => Message::Reply(wire::Reply {
                request_id: request_id.0,
                payload: encode_payload(&answer)?,
            }),
            ControllerMessage::Event(ControllerEvent {
                arm,
                event,
                rest_gripper_angle,
            }) => Message::Feedback(wire::Feedback {
                arm,
                payload: encode_payload(&event)?,
                rest_gripper_angle,
            }),
            ControllerMessage::Request { .. } | ControllerMessage::Shutdown => {
                return Err(unexpected_frame());
            }
        };
        Ok(Self {
            message: Some(message),
        })
    }
}

impl TryFrom<ControllerFrame> for ControllerMessage {
    type Error = io::Error;

    fn try_from(frame: ControllerFrame) -> io::Result<Self> {
        use controller_frame::Message;
        match frame.message {
            Some(Message::Ready(_)) => Ok(Self::Ready),
            Some(Message::Reply(reply)) => Ok(Self::Answer {
                request_id: ControllerRequestId(reply.request_id),
                answer: decode_payload(&reply.payload)?,
            }),
            Some(Message::Feedback(feedback)) => Ok(Self::Event(ControllerEvent {
                arm: feedback.arm,
                event: decode_payload(&feedback.payload)?,
                rest_gripper_angle: feedback.rest_gripper_angle,
            })),
            Some(Message::Hello(_)) | None => Err(unexpected_frame()),
        }
    }
}

impl TryFrom<ControllerMessage> for ServerFrame {
    type Error = io::Error;

    fn try_from(message: ControllerMessage) -> io::Result<Self> {
        use server_frame::Message;
        let message = match message {
            ControllerMessage::Shutdown => Message::Shutdown(wire::Shutdown {}),
            ControllerMessage::Request {
                request_id,
                arm,
                request,
            } => Message::Request(wire::Request {
                request_id: request_id.0,
                arm,
                payload: encode_payload(&request)?,
            }),
            ControllerMessage::Ready
            | ControllerMessage::Answer { .. }
            | ControllerMessage::Event(_) => {
                return Err(unexpected_frame());
            }
        };
        Ok(Self {
            message: Some(message),
        })
    }
}

impl TryFrom<ServerFrame> for ControllerMessage {
    type Error = io::Error;

    fn try_from(frame: ServerFrame) -> io::Result<Self> {
        use server_frame::Message;
        match frame.message {
            Some(Message::Shutdown(_)) => Ok(Self::Shutdown),
            Some(Message::Request(request)) => Ok(Self::Request {
                request_id: ControllerRequestId(request.request_id),
                arm: request.arm,
                request: decode_payload(&request.payload)?,
            }),
            None => Err(unexpected_frame()),
        }
    }
}

use std::sync::Arc;
use std::time::Duration;

use hebbian_rua_core::controller_service::ControllerConnection;
use hebbian_rua_core::controller_transport::ControllerInstanceId;
use tokio::{
    runtime::Handle,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, watch},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use wire::controller_link_client::ControllerLinkClient;
use wire::controller_link_server::ControllerLink;

const STREAM_BUFFER: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct GrpcConnection<Incoming, Outgoing> {
    incoming: Arc<Mutex<Streaming<Incoming>>>,
    outgoing: mpsc::Sender<Outgoing>,
    cancel: watch::Sender<bool>,
    runtime: Handle,
    write_timeout: std::sync::Mutex<Duration>,
    instance: ControllerInstanceId,
    attachment: Option<Arc<OwnedSemaphorePermit>>,
}

impl<Incoming, Outgoing> GrpcConnection<Incoming, Outgoing> {
    fn new(
        incoming: Streaming<Incoming>,
        outgoing: mpsc::Sender<Outgoing>,
        instance: ControllerInstanceId,
    ) -> Self {
        Self {
            incoming: Arc::new(Mutex::new(incoming)),
            outgoing,
            cancel: watch::channel(false).0,
            runtime: Handle::current(),
            write_timeout: std::sync::Mutex::new(HANDSHAKE_TIMEOUT),
            instance,
            attachment: None,
        }
    }

    #[must_use]
    pub fn instance(&self) -> ControllerInstanceId {
        self.instance
    }

    fn check_instance(&self, instance: ControllerInstanceId) -> io::Result<()> {
        if self.instance == instance {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Controller instance mismatch",
            ))
        }
    }
}

async fn wait_for_close(cancellation: &mut watch::Receiver<bool>) {
    let _ = cancellation.wait_for(|closed| *closed).await;
}

fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "Controller gRPC stream closed")
}

fn stream_error(error: Status) -> io::Error {
    let kind = match error.code() {
        tonic::Code::Cancelled | tonic::Code::Unavailable => io::ErrorKind::BrokenPipe,
        _ => transport_io_kind(&error).unwrap_or(io::ErrorKind::InvalidData),
    };
    io::Error::new(kind, error)
}

// WHY: Tonic can wrap an HTTP/2 disconnect in an Unknown gRPC status.
fn transport_io_kind(mut error: &(dyn Error + 'static)) -> Option<io::ErrorKind> {
    loop {
        if let Some(io_error) = error.downcast_ref::<io::Error>() {
            return Some(io_error.kind());
        }
        if let Some(io_error) = error
            .downcast_ref::<h2::Error>()
            .and_then(h2::Error::get_io)
        {
            return Some(io_error.kind());
        }
        error = error.source()?;
    }
}

impl<Incoming, Outgoing> ControllerConnection for GrpcConnection<Incoming, Outgoing>
where
    Incoming: Send + 'static,
    Outgoing: TryFrom<ControllerMessage, Error = io::Error> + Send + 'static,
    ControllerMessage: TryFrom<Incoming, Error = io::Error>,
{
    fn send_message(
        &mut self,
        instance: ControllerInstanceId,
        message: ControllerMessage,
    ) -> io::Result<()> {
        self.check_instance(instance)?;
        let frame = Outgoing::try_from(message)?;
        let timeout = *self
            .write_timeout
            .get_mut()
            .map_err(|_| io::Error::other("Controller timeout lock poisoned"))?;
        self.runtime.block_on(async {
            let mut cancellation = self.cancel.subscribe();
            tokio::select! {
                biased;
                () = wait_for_close(&mut cancellation) => Err(disconnected()),
                result = tokio::time::timeout(timeout, self.outgoing.send(frame)) => {
                    result.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Controller gRPC send timed out"))?
                        .map_err(|_| disconnected())
                }
            }
        })
    }

    fn receive_message(&mut self, instance: ControllerInstanceId) -> io::Result<ControllerMessage> {
        self.check_instance(instance)?;
        self.runtime.block_on(async {
            let mut cancellation = self.cancel.subscribe();
            tokio::select! {
                biased;
                () = wait_for_close(&mut cancellation) => Err(disconnected()),
                result = async { self.incoming.lock().await.message().await } => {
                    ControllerMessage::try_from(result.map_err(stream_error)?.ok_or_else(disconnected)?)
                }
            }
        })
    }

    fn duplicate(&self) -> io::Result<Self> {
        Ok(Self {
            incoming: Arc::clone(&self.incoming),
            outgoing: self.outgoing.clone(),
            cancel: self.cancel.clone(),
            runtime: self.runtime.clone(),
            write_timeout: std::sync::Mutex::new(
                *self
                    .write_timeout
                    .lock()
                    .map_err(|_| io::Error::other("Controller timeout lock poisoned"))?,
            ),
            instance: self.instance,
            attachment: self.attachment.clone(),
        })
    }

    fn set_controller_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        *self
            .write_timeout
            .lock()
            .map_err(|_| io::Error::other("Controller timeout lock poisoned"))? = timeout;
        Ok(())
    }

    fn close(&self) -> io::Result<()> {
        self.cancel.send_replace(true);
        Ok(())
    }
}

pub type ServerConnection = GrpcConnection<ControllerFrame, ServerFrame>;

pub(crate) enum ControllerAssignment {
    LocalLaunch {
        instance: ControllerInstanceId,
        configuration_id: uuid::Uuid,
    },
    Provisioned(PublishedConfiguration),
}

use crate::controller_bootstrap::{CONFIGURATION_LIMIT, PublishedConfiguration};

pub struct ControllerIngress {
    credential: String,
    assignment: ControllerAssignment,
    arms: std::collections::BTreeSet<String>,
    accepted: std::sync::mpsc::SyncSender<ServerConnection>,
    attachment: Arc<Semaphore>,
    pairing_code_file: Option<std::path::PathBuf>,
    trace_directories: std::collections::BTreeMap<String, std::path::PathBuf>,
    trace_uploads: Semaphore,
    trace_archive: Option<recordings::TraceArchive>,
}

impl ControllerIngress {
    #[must_use]
    pub(crate) fn new(
        credential: String,
        assignment: ControllerAssignment,
        arms: std::collections::BTreeSet<String>,
    ) -> (Self, std::sync::mpsc::Receiver<ServerConnection>) {
        let (sender, accepted) = std::sync::mpsc::sync_channel(1);
        (
            Self {
                credential,
                assignment,
                arms,
                accepted: sender,
                attachment: Arc::new(Semaphore::new(1)),
                pairing_code_file: None,
                trace_directories: std::collections::BTreeMap::new(),
                trace_uploads: Semaphore::new(1),
                trace_archive: None,
            },
            accepted,
        )
    }
    pub(crate) fn with_pairing_code_file(mut self, path: Option<std::path::PathBuf>) -> Self {
        self.pairing_code_file = path;
        self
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
        let path = self.pairing_code_file.clone().ok_or_else(|| {
            Status::failed_precondition("Pairing is not configured for this controller group")
        })?;
        let code = uuid::Uuid::parse_str(&request.into_inner().code)
            .map_err(|_| Status::unauthenticated("Invalid, expired, or used pairing code"))?;
        let redeemed = tokio::task::spawn_blocking(move || crate::controller_pairing::redeem_code(&path, code))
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
        match &self.assignment {
            ControllerAssignment::Provisioned(configuration) => {
                Ok(Response::new(configuration.bundle()))
            }
            ControllerAssignment::LocalLaunch { .. } => Err(Status::failed_precondition(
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
        let (wrong_instance, expected_configuration_id) = match &self.assignment {
            ControllerAssignment::LocalLaunch {
                instance: expected,
                configuration_id,
            } => (instance != *expected, *configuration_id),
            ControllerAssignment::Provisioned(configuration) => (false, configuration.id),
        };
        if wrong_instance || !hello.arms.iter().eq(self.arms.iter()) {
            return Err(Status::permission_denied(
                "Controller identity or arm assignment mismatch",
            ));
        }
        let configuration_id = uuid::Uuid::from_slice(&hello.configuration_id)
            .map_err(|_| Status::invalid_argument("Expected a controller configuration ID"))?;
        if configuration_id != expected_configuration_id {
            return Err(Status::aborted(
                "Controller configuration changed; reload the assigned configuration",
            ));
        }
        let attachment = Arc::clone(&self.attachment)
            .try_acquire_owned()
            .map_err(|_| Status::already_exists("Controller already attached"))?;
        let (outgoing, frames) = mpsc::channel(STREAM_BUFFER);
        let mut connection = GrpcConnection::new(incoming, outgoing, instance);
        connection.attachment = Some(Arc::new(attachment));
        let mut cancellation = connection.cancel.subscribe();
        self.accepted
            .try_send(connection)
            .map_err(|_| Status::unavailable("Controller supervisor stopped"))?;

        let (responses, stream) = mpsc::channel(STREAM_BUFFER);
        tokio::spawn(async move {
            let mut frames = frames;
            loop {
                tokio::select! {
                    () = wait_for_close(&mut cancellation) => break,
                    () = responses.closed() => break,
                    frame = frames.recv() => {
                        let Some(frame) = frame else { break; };
                        tokio::select! {
                            () = wait_for_close(&mut cancellation) => break,
                            result = responses.send(Ok(frame)) => if result.is_err() { break; },
                        }
                    }
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }
}

fn authenticated_request<T>(message: T, credential: &str) -> anyhow::Result<Request<T>> {
    let mut request = Request::new(message);
    let mut authorization: tonic::metadata::MetadataValue<_> =
        format!("Bearer {credential}").parse()?;
    authorization.set_sensitive(true);
    request
        .metadata_mut()
        .insert("authorization", authorization);
    Ok(request)
}

pub async fn upload_controller_trace(
    endpoint: tonic::transport::Endpoint,
    credential: &str,
    arm: &str,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt as _;
    use wire::trace_upload_frame::Message;

    let mut file = tokio::fs::File::open(path).await?;
    let size_bytes = file.metadata().await?.len();
    anyhow::ensure!(
        (1..=crate::controller_trace_upload::MAX_TRACE_BYTES).contains(&size_bytes),
        "Controller trace size is outside the upload limit"
    );
    let mut client =
        ControllerLinkClient::connect(endpoint.connect_timeout(HANDSHAKE_TIMEOUT)).await?;
    let (sender, frames) = mpsc::channel(2);
    let mut request = authenticated_request(ReceiverStream::new(frames), credential)?;
    request.set_timeout(Duration::from_secs(50));
    let send_frames = async move {
        sender
            .send(wire::TraceUploadFrame {
                message: Some(Message::Header(wire::TraceUploadHeader {
                    arm: arm.to_owned(),
                    size_bytes,
                })),
            })
            .await?;
        let mut digest = Sha256::new();
        let mut buffer = vec![0; crate::controller_trace_upload::MAX_CHUNK_BYTES];
        loop {
            let count = file.read(&mut buffer).await?;
            if count == 0 {
                return Ok::<_, anyhow::Error>(format!("{:x}", digest.finalize()));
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
    for (arm, directory) in directories {
        if let Err(error) = ship_arm(endpoint, credential, arm, directory).await {
            tracing::debug!(%arm, %error, "Controller trace remains queued locally");
        }
    }
}

async fn ship_arm(
    endpoint: &tonic::transport::Endpoint,
    credential: &str,
    arm: &str,
    directory: &std::path::Path,
) -> anyhow::Result<()> {
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut traces = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(timestamp) = name
            .to_str()
            .and_then(|name| name.strip_prefix("controller-"))
            .and_then(|name| name.strip_suffix("-trace.jsonl"))
            .and_then(|timestamp| timestamp.parse::<u128>().ok())
        else {
            continue;
        };
        if entry.file_type().await?.is_file() && entry.metadata().await?.len() > 0 {
            traces.push((timestamp, entry.path()));
        }
    }
    traces.sort_unstable_by_key(|(timestamp, _)| *timestamp);
    for (_, trace) in traces {
        upload_controller_trace(endpoint.clone(), credential, arm, &trace).await?;
        tokio::fs::remove_file(&trace).await?;
    }
    Ok(())
}

pub async fn redeem_controller_pairing_code(
    endpoint: tonic::transport::Endpoint,
    code: uuid::Uuid,
) -> anyhow::Result<uuid::Uuid> {
    let mut client =
        ControllerLinkClient::connect(endpoint.connect_timeout(HANDSHAKE_TIMEOUT)).await?;
    let request = wire::PairingRequest {
        code: code.to_string(),
    };
    let response =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, client.redeem_pairing_code(request)).await??;
    Ok(uuid::Uuid::parse_str(&response.into_inner().credential)?)
}

pub async fn fetch_controller_configuration(
    endpoint: tonic::transport::Endpoint,
    credential: &str,
) -> anyhow::Result<wire::ControllerConfiguration> {
    let mut client = ControllerLinkClient::connect(endpoint.connect_timeout(HANDSHAKE_TIMEOUT))
        .await?
        .max_decoding_message_size(CONFIGURATION_LIMIT);
    let request = authenticated_request(wire::ConfigurationRequest {}, credential)?;
    Ok(
        tokio::time::timeout(Duration::from_secs(30), client.get_configuration(request))
            .await??
            .into_inner(),
    )
}

pub async fn connect_controller(
    endpoint: tonic::transport::Endpoint,
    credential: &str,
    instance: ControllerInstanceId,
    arms: Vec<String>,
    configuration_id: uuid::Uuid,
) -> anyhow::Result<GrpcConnection<ServerFrame, ControllerFrame>> {
    let endpoint = endpoint
        .connect_timeout(HANDSHAKE_TIMEOUT)
        // WHY: Arm feedback and the hardware guard enforce their own deadlines.
        // HTTP/2 pings detect a dead transport without racing those checks.
        .http2_keep_alive_interval(Duration::from_secs(15))
        .keep_alive_timeout(Duration::from_secs(10));
    let mut client = ControllerLinkClient::connect(endpoint).await?;
    let (outgoing, frames) = mpsc::channel(STREAM_BUFFER);
    outgoing
        .send(ControllerFrame {
            message: Some(controller_frame::Message::Hello(wire::Hello {
                instance_id: instance.0.to_vec(),
                arms,
                configuration_id: configuration_id.as_bytes().to_vec(),
            })),
        })
        .await?;
    let request = authenticated_request(ReceiverStream::new(frames), credential)?;
    let incoming = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.attach(request))
        .await??
        .into_inner();
    Ok(GrpcConnection::new(incoming, outgoing, instance))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::{Endpoint, Server};
    use wire::controller_link_server::ControllerLinkServer;

    fn test_configuration(
        arm: &str,
        directory: &std::path::Path,
    ) -> anyhow::Result<PublishedConfiguration> {
        use hebbian_rua_core::profile::{
            JointLimitSource, controller_config_input, load_robot_profile,
        };
        let profiles = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots");
        let profile = load_robot_profile(&profiles, "so101-sim-only-no-real-arm")?;
        let config = controller_config_input(&profile, arm, JointLimitSource::Urdf, directory)?;
        let config_path = directory.join("arm.json");
        std::fs::write(&config_path, serde_json::to_vec(&config)?)?;
        PublishedConfiguration::load(
            vec![(arm.to_owned(), config_path)],
            &std::collections::BTreeMap::new(),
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
        let arms = vec![("arm".into(), config_path)];
        crate::controller_bootstrap::local_configuration_id(&arms)?;
        let error = PublishedConfiguration::load(arms, &std::collections::BTreeMap::new())
            .err()
            .expect("remote transfer rejects the external mesh");
        assert!(format!("{error:#}").contains("Invalid relative controller asset path"));
        Ok(())
    }

    async fn assert_assigned_configuration(
        endpoint: &Endpoint,
        credential: &str,
        arm: &str,
        configuration_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        let refusal = fetch_controller_configuration(endpoint.clone(), "other credential").await;
        assert_eq!(
            refusal
                .err()
                .and_then(|error| error.downcast::<Status>().ok())
                .map(|status| status.code()),
            Some(tonic::Code::Unauthenticated),
        );
        let assigned = fetch_controller_configuration(endpoint.clone(), credential).await?;
        assert_eq!(assigned.configuration_id, configuration_id.as_bytes());
        assert_eq!(assigned.arms.len(), 1);
        assert_eq!(assigned.arms[0].name, arm);
        let packaged: hebbian_rua_core::config::ControllerConfigInput =
            serde_json::from_slice(&assigned.arms[0].config_json)?;
        assert_eq!(packaged.urdf, "model.urdf");
        assert!(assigned.arms[0].assets.iter().any(|asset| {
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
            ControllerAssignment::LocalLaunch {
                instance: ControllerInstanceId([1; 16]),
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
        let upload = |arm: &str, size_bytes| {
            tokio_stream::iter([
                wire::TraceUploadFrame {
                    message: Some(Message::Header(wire::TraceUploadHeader {
                        arm: arm.into(),
                        size_bytes,
                    })),
                },
                wire::TraceUploadFrame {
                    message: Some(Message::Chunk(bytes.to_vec())),
                },
            ])
        };
        let size = bytes.len() as u64;
        for (arm, size, token, expected) in [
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
                .upload_trace(authenticated_request(upload(arm, size), token)?)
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
        ship_controller_traces(&endpoint, &credential, &spool).await;
        assert!(!trace.exists());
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
        let path = controller.path().join("trace.jsonl");
        let bytes = b"{\"cycle\":1}\n";
        std::fs::write(&path, bytes)?;
        let store = Arc::new(object_store::memory::InMemory::new());
        let archive = recordings::RecordingArchive::new(store.clone(), "staging/left")?.traces();
        let other = recordings::RecordingArchive::new(store, "staging/right")?.traces();
        let (ingress, _accepted) = ControllerIngress::new(
            credential.clone(),
            ControllerAssignment::LocalLaunch {
                instance: ControllerInstanceId([1; 16]),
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
            &tokio::runtime::Handle::current(),
            vec![],
            Arc::new(crate::run_telemetry::LiveRunStore::default()),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
            "application/gzip"
        );
        assert!(download.bytes().await?.starts_with(&[0x1f, 0x8b]));
        http.abort();
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_listener_only_accepts_its_assigned_controller() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = Endpoint::from_shared(format!("http://{}", listener.local_addr()?))?;
        let arm = String::from("arm");
        let credential = uuid::Uuid::new_v4().to_string();
        let temporary = tempfile::tempdir()?;
        let configuration = test_configuration(&arm, temporary.path())?;
        let configuration_id = configuration.id;
        let (ingress, accepted) = ControllerIngress::new(
            credential.clone(),
            ControllerAssignment::Provisioned(configuration),
            [arm.clone()].into(),
        );
        tokio::spawn(
            Server::builder()
                .add_service(ControllerLinkServer::new(ingress))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        assert_assigned_configuration(&endpoint, &credential, &arm, configuration_id).await?;
        let instance = ControllerInstanceId([1; 16]);
        let cases = [
            (
                "other credential",
                arm.clone(),
                configuration_id,
                tonic::Code::Unauthenticated,
            ),
            (
                credential.as_str(),
                "other_arm".into(),
                configuration_id,
                tonic::Code::PermissionDenied,
            ),
            (
                credential.as_str(),
                arm.clone(),
                uuid::Uuid::new_v4(),
                tonic::Code::Aborted,
            ),
        ];
        for (credential, arm, configuration_id, expected) in cases {
            let refused = connect_controller(
                endpoint.clone(),
                credential,
                instance,
                vec![arm],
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
        let controller = connect_controller(
            endpoint.clone(),
            &credential,
            instance,
            vec![arm.clone()],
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
            vec![arm.clone()],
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
            vec![arm],
            configuration_id,
        )
        .await?;
        assert_eq!(accepted.try_recv()?.instance(), replacement);
        Ok(())
    }
}
