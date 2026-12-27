pub mod assets;
pub mod motor;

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

use hebbian_rua_controller::controller_transport::{
    ControllerEvent, ControllerMessage, ControllerRequestId, MotorAttachmentId, MotorRuntimeId,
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

impl TryFrom<&ControllerMessage> for ControllerFrame {
    type Error = io::Error;

    fn try_from(message: &ControllerMessage) -> io::Result<Self> {
        use controller_frame::Message;
        let message = match message {
            ControllerMessage::Ready(id) => Message::Ready(wire::Ready {
                motor_runtime_id: id.map(|id| id.0.to_vec()),
            }),
            ControllerMessage::Answer { request_id, answer } => Message::Reply(wire::Reply {
                request_id: request_id.0,
                payload: encode_payload(answer)?,
            }),
            ControllerMessage::Event(
                feedback @ ControllerEvent {
                    control_group,
                    event,
                    rest_gripper_angle,
                },
            ) => Message::Feedback(wire::Feedback {
                control_group: control_group.clone(),
                payload: encode_payload(event)?,
                state_sample: feedback.is_sample(),
                rest_gripper_angle: *rest_gripper_angle,
            }),
            ControllerMessage::Request { .. }
            | ControllerMessage::Shutdown
            | ControllerMessage::Activated(_) => {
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
            Some(Message::Ready(ready)) => Ok(Self::Ready(
                ready
                    .motor_runtime_id
                    .map(|bytes| {
                        bytes
                            .try_into()
                            .map(MotorRuntimeId)
                            .map_err(|_| unexpected_frame())
                    })
                    .transpose()?,
            )),
            Some(Message::Reply(reply)) => Ok(Self::Answer {
                request_id: ControllerRequestId(reply.request_id),
                answer: decode_payload(&reply.payload)?,
            }),
            Some(Message::Feedback(feedback)) => Ok(Self::Event(ControllerEvent {
                control_group: feedback.control_group,
                event: decode_payload(&feedback.payload)?,
                rest_gripper_angle: feedback.rest_gripper_angle,
            })),
            Some(Message::Hello(_)) | None => Err(unexpected_frame()),
        }
    }
}

impl TryFrom<&ControllerMessage> for ServerFrame {
    type Error = io::Error;

    fn try_from(message: &ControllerMessage) -> io::Result<Self> {
        use server_frame::Message;
        let message = match message {
            ControllerMessage::Shutdown => Message::Shutdown(wire::Shutdown {}),
            ControllerMessage::Activated(id) => Message::Activated(wire::Activated {
                attachment_id: id.0.to_vec(),
            }),
            ControllerMessage::Request {
                request_id,
                control_group,
                request,
            } => Message::Request(wire::Request {
                request_id: request_id.0,
                control_group: control_group.clone(),
                payload: encode_payload(request)?,
            }),
            ControllerMessage::Ready(_)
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
            Some(Message::Activated(message)) => Ok(Self::Activated(MotorAttachmentId(
                message
                    .attachment_id
                    .try_into()
                    .map_err(|_| unexpected_frame())?,
            ))),
            Some(Message::Request(request)) => Ok(Self::Request {
                request_id: ControllerRequestId(request.request_id),
                control_group: request.control_group,
                request: decode_payload(&request.payload)?,
            }),
            None => Err(unexpected_frame()),
        }
    }
}

use std::sync::Arc;
use std::time::Duration;

use hebbian_rua_controller::controller_transport::ControllerConnection;
use hebbian_rua_controller::controller_transport::ControllerInstanceId;
use tokio::{
    runtime::Handle,
    sync::{Mutex, mpsc, watch},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Status, Streaming};

use wire::controller_link_client::ControllerLinkClient;

pub const STREAM_BUFFER: usize = 16;
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct GrpcConnection<Incoming, Outgoing> {
    incoming: Arc<Mutex<Streaming<Incoming>>>,
    outgoing: mpsc::Sender<Outgoing>,
    cancel: watch::Sender<bool>,
    runtime: Handle,
    write_timeout: std::sync::Mutex<Duration>,
    instance: ControllerInstanceId,
    attachment: Option<Arc<dyn Send + Sync>>,
}

impl<Incoming, Outgoing> GrpcConnection<Incoming, Outgoing> {
    #[must_use]
    pub fn new(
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
    pub fn accept(
        incoming: Streaming<Incoming>,
        instance: ControllerInstanceId,
    ) -> (Self, ReceiverStream<Result<Outgoing, Status>>)
    where
        Outgoing: Send + 'static,
    {
        let (outgoing, frames) = mpsc::channel(STREAM_BUFFER);
        let connection = Self::new(incoming, outgoing, instance);
        let mut cancellation = connection.cancel.subscribe();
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
        (connection, ReceiverStream::new(stream))
    }

    #[must_use]
    pub fn instance(&self) -> ControllerInstanceId {
        self.instance
    }

    pub fn retain_attachment(&mut self, attachment: impl Send + Sync + 'static) {
        self.attachment = Some(Arc::new(attachment));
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
    // WHY: All other gRPC status codes share the same transport error mapping.
    #[allow(clippy::wildcard_enum_match_arm)]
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

impl<Incoming: Send + 'static, Outgoing> GrpcConnection<Incoming, Outgoing> {
    pub fn receive_frame_until(
        &mut self,
        instance: ControllerInstanceId,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<Incoming> {
        self.check_instance(instance)?;
        self.runtime.block_on(async {
            let mut cancellation = self.cancel.subscribe();
            let read = async { self.incoming.lock().await.message().await };
            let expires = async {
                match deadline {
                    Some(end) => tokio::time::sleep_until(end.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = wait_for_close(&mut cancellation) => Err(disconnected()),
                () = expires => Err(io::ErrorKind::TimedOut.into()),
                result = read => result.map_err(stream_error)?.ok_or_else(disconnected),
            }
        })
    }
}

impl<Incoming, Outgoing> ControllerConnection for GrpcConnection<Incoming, Outgoing>
where
    Incoming: Send + 'static,
    Outgoing:
        for<'message> TryFrom<&'message ControllerMessage, Error = io::Error> + Send + 'static,
    ControllerMessage: TryFrom<Incoming, Error = io::Error>,
{
    fn send_message(
        &mut self,
        instance: ControllerInstanceId,
        message: &ControllerMessage,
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
        self.receive_frame_until(instance, None)?.try_into()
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

pub fn authenticated_request<T>(message: T, credential: &str) -> anyhow::Result<Request<T>> {
    let mut request = Request::new(message);
    let mut authorization: tonic::metadata::MetadataValue<_> =
        format!("Bearer {credential}").parse()?;
    authorization.set_sensitive(true);
    request
        .metadata_mut()
        .insert("authorization", authorization);
    Ok(request)
}

pub const CONFIGURATION_LIMIT: usize = 32 * 1024 * 1024;
const CONFIGURATION_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const MODEL_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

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

pub fn controller_channel(endpoint: tonic::transport::Endpoint) -> tonic::transport::Channel {
    endpoint
        .connect_timeout(HANDSHAKE_TIMEOUT)
        // WHY: Control group feedback and the hardware guard enforce their own deadlines.
        // HTTP/2 pings detect a dead transport without racing those checks.
        .http2_keep_alive_interval(Duration::from_secs(15))
        .keep_alive_timeout(Duration::from_secs(10))
        .connect_lazy()
}

pub async fn fetch_controller_manifest(
    channel: tonic::transport::Channel,
    credential: &str,
    limit: usize,
) -> anyhow::Result<wire::ControllerConfiguration> {
    let mut client = ControllerLinkClient::new(channel).max_decoding_message_size(limit);
    let request = authenticated_request(wire::ConfigurationRequest {}, credential)?;
    Ok(tokio::time::timeout(
        CONFIGURATION_DOWNLOAD_TIMEOUT,
        client.get_configuration(request),
    )
    .await??
    .into_inner())
}

pub async fn fetch_controller_model(
    channel: tonic::transport::Channel,
    credential: &str,
    digest: &[u8; 32],
    limit: usize,
) -> anyhow::Result<wire::ControllerModel> {
    let mut client = ControllerLinkClient::new(channel).max_decoding_message_size(limit);
    let request = authenticated_request(
        wire::ModelRequest {
            digest: digest.to_vec(),
        },
        credential,
    )?;
    let model = tokio::time::timeout(MODEL_DOWNLOAD_TIMEOUT, client.get_model(request))
        .await??
        .into_inner();
    anyhow::ensure!(
        model.digest() == *digest,
        "Downloaded controller model does not match its digest"
    );
    Ok(model)
}

pub async fn connect_controller(
    endpoint: tonic::transport::Endpoint,
    credential: &str,
    instance: ControllerInstanceId,
    control_groups: Vec<String>,
    configuration_id: uuid::Uuid,
) -> anyhow::Result<GrpcConnection<ServerFrame, ControllerFrame>> {
    let stream = attach_controller(
        controller_channel(endpoint),
        credential,
        instance,
        control_groups,
        configuration_id,
        None,
    )
    .await?;
    Ok(GrpcConnection::new(
        stream.incoming,
        stream.outgoing,
        instance,
    ))
}

// WHY: Forward authenticated frames to a separate motor runtime without decoding and re-encoding JSON.
pub struct ControllerStream {
    pub incoming: Streaming<ServerFrame>,
    pub outgoing: mpsc::Sender<ControllerFrame>,
}

struct FeedbackStream {
    frames: mpsc::Receiver<ControllerFrame>,
    pending: std::collections::VecDeque<ControllerFrame>,
}

impl tokio_stream::Stream for FeedbackStream {
    type Item = ControllerFrame;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use hebbian_rua_controller::feedback::{Delivery, enqueue};
        use std::task::Poll;
        if self.pending.is_empty() {
            let Some(first) = std::task::ready!(self.frames.poll_recv(context)) else {
                return Poll::Ready(None);
            };
            self.pending.push_back(first);
        }
        // WHY: Refresh between polls while retaining bounded backpressure.
        for _ in self.pending.len()..STREAM_BUFFER {
            let Ok(frame) = self.frames.try_recv() else {
                break;
            };
            enqueue(&mut self.pending, frame, |frame| match &frame.message {
                Some(controller_frame::Message::Feedback(feedback)) if feedback.state_sample => {
                    Delivery::Sample(&feedback.control_group)
                }
                Some(controller_frame::Message::Reply(_)) => Delivery::Reply,
                _ => Delivery::Ordered,
            });
        }
        Poll::Ready(self.pending.pop_front())
    }
}

pub async fn attach_controller(
    channel: tonic::transport::Channel,
    credential: &str,
    instance: ControllerInstanceId,
    control_groups: Vec<String>,
    configuration_id: uuid::Uuid,
    board_serial: Option<String>,
) -> anyhow::Result<ControllerStream> {
    let mut client = ControllerLinkClient::new(channel);
    let (outgoing, frames) = mpsc::channel(STREAM_BUFFER);
    outgoing
        .send(ControllerFrame {
            message: Some(controller_frame::Message::Hello(wire::Hello {
                instance_id: instance.0.to_vec(),
                control_groups,
                configuration_id: configuration_id.as_bytes().to_vec(),
                board_serial,
            })),
        })
        .await?;
    let request = authenticated_request(
        FeedbackStream {
            frames,
            pending: std::collections::VecDeque::new(),
        },
        credential,
    )?;
    let incoming = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.attach(request))
        .await??
        .into_inner();
    Ok(ControllerStream { incoming, outgoing })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_reader_gets_replies_and_latest_samples_without_crossing_logged_events() {
        use controller_frame::Message;
        use tokio_stream::StreamExt;
        let sample = |control_group: &str, sequence| {
            Message::Feedback(wire::Feedback {
                control_group: control_group.into(),
                payload: vec![sequence],
                state_sample: true,
                rest_gripper_angle: None,
            })
        };
        let reply = |request_id| {
            Message::Reply(wire::Reply {
                request_id,
                payload: vec![],
            })
        };
        let logged = Message::Feedback(wire::Feedback {
            control_group: "left".into(),
            payload: vec![4],
            state_sample: false,
            rest_gripper_angle: None,
        });
        let (sender, frames) = mpsc::channel(STREAM_BUFFER);
        let mut stream = FeedbackStream {
            frames,
            pending: std::collections::VecDeque::new(),
        };
        let send = |message| {
            sender
                .try_send(ControllerFrame {
                    message: Some(message),
                })
                .unwrap();
        };
        send(sample("right", 0));
        send(sample("left", 1));
        assert_eq!(
            stream.next().await.unwrap().message,
            Some(sample("right", 0))
        );
        for message in [
            sample("right", 2),
            reply(1),
            sample("left", 3),
            logged.clone(),
            sample("left", 5),
            reply(2),
            reply(3),
            sample("left", 6),
        ] {
            send(message);
        }
        drop(sender);
        assert_eq!(
            stream
                .map(|frame| frame.message.unwrap())
                .collect::<Vec<_>>()
                .await,
            [
                reply(1),
                sample("left", 3),
                sample("right", 2),
                logged,
                reply(2),
                reply(3),
                sample("left", 6)
            ]
        );
    }

    fn action_step_frame(action: &serde_json::Value) -> ServerFrame {
        let payload = serde_json::to_vec(&serde_json::json!({
            "ActionStep": {
                "fencing_tokens": {"left": 0},
                "trace_context": null,
                "actions": [action],
            }
        }))
        .unwrap();
        ServerFrame {
            message: Some(server_frame::Message::Request(wire::Request {
                request_id: 3,
                control_group: "left".into(),
                payload,
            })),
        }
    }

    #[test]
    fn an_action_frame_must_declare_exactly_the_resources_it_targets() {
        let mut gripper = serde_json::json!({
            "control_group": "left",
            "kind": "gripper",
            "gripper": {"angle": 0.2, "joint_speed": null}
        });
        let mut paired = gripper.clone();
        paired["kind"] = "move_and_gripper".into();
        paired["movement"] = serde_json::json!({"PolicyPose": {
            "label": "reach",
            "position": [0.2, 0.0, 0.2],
            "orientation": {"kind": "quaternion", "quaternion": [0.0, 0.0, 0.0, 1.0]}
        }});
        for action in [&gripper, &paired] {
            let message = ControllerMessage::try_from(action_step_frame(action)).unwrap();
            let Some(server_frame::Message::Request(request)) =
                ServerFrame::try_from(&message).unwrap().message
            else {
                panic!("expected an action step request");
            };
            let payload: serde_json::Value = serde_json::from_slice(&request.payload).unwrap();
            assert_eq!(&payload["ActionStep"]["actions"][0], action);
        }
        paired["kind"] = "gripper".into();
        gripper["gripper"] = serde_json::Value::Null;
        for invalid in [paired, gripper] {
            assert_eq!(
                ControllerMessage::try_from(action_step_frame(&invalid))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData,
            );
        }
    }
}
