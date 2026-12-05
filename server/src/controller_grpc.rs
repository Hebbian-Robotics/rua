#[allow(
    clippy::default_trait_access,
    clippy::doc_markdown,
    clippy::excessive_nesting,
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

pub enum ControllerAssignment {
    LocalLaunch(ControllerInstanceId),
    Provisioned,
}

pub struct ControllerIngress {
    credential: String,
    assignment: ControllerAssignment,
    arms: std::collections::BTreeSet<String>,
    accepted: std::sync::mpsc::SyncSender<ServerConnection>,
    attachment: Arc<Semaphore>,
}

impl ControllerIngress {
    #[must_use]
    pub fn new(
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
            },
            accepted,
        )
    }
}

#[tonic::async_trait]
impl ControllerLink for ControllerIngress {
    type AttachStream = ReceiverStream<Result<ServerFrame, Status>>;

    async fn attach(
        &self,
        request: Request<Streaming<ControllerFrame>>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        let bearer = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        if bearer != Some(self.credential.as_str()) {
            return Err(Status::unauthenticated("Invalid controller credential"));
        }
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
        let wrong_instance = match self.assignment {
            ControllerAssignment::LocalLaunch(expected) => instance != expected,
            ControllerAssignment::Provisioned => false,
        };
        if wrong_instance || !hello.arms.iter().eq(self.arms.iter()) {
            return Err(Status::permission_denied(
                "Controller identity or arm assignment mismatch",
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

pub async fn connect_controller(
    endpoint: tonic::transport::Endpoint,
    credential: &str,
    instance: ControllerInstanceId,
    arms: Vec<String>,
) -> anyhow::Result<GrpcConnection<ServerFrame, ControllerFrame>> {
    let endpoint = endpoint
        .connect_timeout(HANDSHAKE_TIMEOUT)
        .http2_keep_alive_interval(Duration::from_secs(1))
        .keep_alive_timeout(Duration::from_secs(1));
    let mut client = ControllerLinkClient::connect(endpoint).await?;
    let (outgoing, frames) = mpsc::channel(STREAM_BUFFER);
    outgoing
        .send(ControllerFrame {
            message: Some(controller_frame::Message::Hello(wire::Hello {
                instance_id: instance.0.to_vec(),
                arms,
            })),
        })
        .await?;
    let mut request = Request::new(ReceiverStream::new(frames));
    let mut authorization: tonic::metadata::MetadataValue<_> =
        format!("Bearer {credential}").parse()?;
    authorization.set_sensitive(true);
    request
        .metadata_mut()
        .insert("authorization", authorization);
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

    #[tokio::test]
    async fn a_station_only_accepts_its_assigned_controller() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = Endpoint::from_shared(format!("http://{}", listener.local_addr()?))?;
        let arm = String::from("arm");
        let credential = uuid::Uuid::new_v4().to_string();
        let (ingress, accepted) = ControllerIngress::new(
            credential.clone(),
            ControllerAssignment::Provisioned,
            [arm.clone()].into(),
        );
        let listener_task = tokio::spawn(
            Server::builder()
                .add_service(ControllerLinkServer::new(ingress))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let instance = ControllerInstanceId([1; 16]);
        let cases = [
            (
                "other credential",
                arm.clone(),
                tonic::Code::Unauthenticated,
            ),
            (
                credential.as_str(),
                "other_arm".into(),
                tonic::Code::PermissionDenied,
            ),
        ];
        for (credential, arm, expected) in cases {
            let refused =
                connect_controller(endpoint.clone(), credential, instance, vec![arm]).await;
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
        let controller =
            connect_controller(endpoint.clone(), &credential, instance, vec![arm.clone()]).await?;
        let session = accepted.try_recv()?;
        assert_eq!(session.instance(), instance);

        let replacement = ControllerInstanceId([2; 16]);
        let refused = connect_controller(
            endpoint.clone(),
            &credential,
            replacement,
            vec![arm.clone()],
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
        let _replacement =
            connect_controller(endpoint, &credential, replacement, vec![arm]).await?;
        assert_eq!(accepted.try_recv()?.instance(), replacement);
        listener_task.abort();
        Ok(())
    }
}
