use crate::{
    CONFIGURATION_LIMIT, STREAM_BUFFER, unexpected_frame,
    wire::{self, MotorInput, motor_input::Message, motor_runtime_client::MotorRuntimeClient},
};
use anyhow::Context;
use hebbian_rua_controller::controller_transport::{ControllerInstanceId, ControllerMessage};
use sha2::{Digest, Sha256};
use std::{io, path::Path};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Endpoint;

// INVARIANT: Change this when the local handshake, controller frames or their semantics diverge.
pub const MOTOR_PROTOCOL: u32 = 2;
pub const MOTOR_FRAME_LIMIT: usize = 4 * 1024 * 1024;

// INVARIANT: The local link binds the assignment to the enrollment without
// passing a cloud credential to the motor runtime.
#[must_use]
pub fn motor_enrollment(endpoint: &Endpoint, credential: &str) -> [u8; 32] {
    let mut enrollment = Sha256::new();
    enrollment.update(endpoint.uri().to_string());
    enrollment.update([0]);
    enrollment.update(credential);
    enrollment.finalize().into()
}

pub struct MotorStream {
    pub requests: mpsc::Sender<MotorInput>,
    pub feedback: tonic::Streaming<wire::ControllerFrame>,
}

pub async fn attach_motor(
    address: &Path,
    instance: ControllerInstanceId,
    configuration: wire::ControllerConfiguration,
    enrollment: [u8; 32],
) -> anyhow::Result<MotorStream> {
    let path = address
        .to_str()
        .context("Motor socket path must be UTF-8")?;
    let channel = Endpoint::from_shared(format!("unix://{path}"))?
        .connect()
        .await?;
    let (requests, frames) = mpsc::channel(STREAM_BUFFER);
    requests
        .send(MotorInput {
            message: Some(Message::Hello(wire::MotorHello {
                protocol: MOTOR_PROTOCOL,
                instance: instance.0.to_vec(),
                configuration: Some(configuration),
                enrollment: enrollment.to_vec(),
            })),
        })
        .await?;
    let feedback = MotorRuntimeClient::new(channel)
        .max_encoding_message_size(CONFIGURATION_LIMIT)
        .max_decoding_message_size(MOTOR_FRAME_LIMIT)
        .attach(ReceiverStream::new(frames))
        .await?
        .into_inner();
    Ok(MotorStream { requests, feedback })
}

#[derive(Debug)]
pub struct ControllerUpdate;

impl std::fmt::Display for ControllerUpdate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Controller requested an update")
    }
}
impl std::error::Error for ControllerUpdate {}

impl TryFrom<wire::MotorInput> for ControllerMessage {
    type Error = io::Error;

    fn try_from(input: wire::MotorInput) -> io::Result<Self> {
        // CONSTRAINT: Only the initial assignment may use the larger configuration limit.
        if prost::Message::encoded_len(&input) > MOTOR_FRAME_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Oversized motor command",
            ));
        }
        match input.message {
            Some(Message::Server(frame)) => frame.try_into(),
            Some(Message::Detach(_)) => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, ControllerUpdate))
            }
            Some(Message::Hello(_)) | None => Err(unexpected_frame()),
        }
    }
}
