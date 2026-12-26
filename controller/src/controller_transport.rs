use std::collections::BTreeMap;
use std::io;
use std::time::Duration;
// INVARIANT: Bind each connection to one controller instance. Never replay requests after disconnect: resolve outstanding work as interrupted or unknown so old commands cannot execute on a replacement.

#[cfg(test)]
use std::io::{Read, Write};

use crate::action_step::PreparedControlGroupAction;
use hebbian_contracts::{
    Command, CommandRecord, ControlGroupRecord, Event, RejectionReason, TraceContext,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct ControllerInstanceId(pub [u8; 16]);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct MotorRuntimeId(pub [u8; 16]);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MotorAttachmentId(pub [u8; 16]);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct ControllerRequestId(pub u64);

#[derive(Debug, Deserialize, Serialize)]
pub enum ControllerRequest {
    ControlHandoffReadiness,
    CancelCommand {
        command_id: hebbian_contracts::CommandId,
    },
    Submit {
        command: Box<Command>,
        fencing_token: u64,
        trace_context: Option<TraceContext>,
    },
    ActionStep {
        actions: Vec<PreparedControlGroupAction>,
        fencing_tokens: BTreeMap<String, u64>,
        trace_context: Option<TraceContext>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub enum ControllerAnswer {
    ControlHandoffReadiness(bool),
    CancelledCommand,
    Submitted(Box<CommandRecord>),
    ActionStep(Vec<ControlGroupRecord>),
    Refused {
        reason: RejectionReason,
        detail: String,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub enum ControllerMessage {
    Ready(Option<MotorRuntimeId>),
    Activated(MotorAttachmentId),
    Shutdown,
    Request {
        request_id: ControllerRequestId,
        control_group: String,
        request: ControllerRequest,
    },
    Answer {
        request_id: ControllerRequestId,
        answer: ControllerAnswer,
    },
    Event(ControllerEvent),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ControllerEvent {
    pub control_group: String,
    pub event: Box<Event>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest_gripper_angle: Option<f64>,
}

impl ControllerEvent {
    #[must_use]
    pub fn is_sample(&self) -> bool {
        matches!(*self.event, Event::State(_))
    }

    #[must_use]
    pub fn new(control_group: String, event: Event) -> Self {
        let rest_gripper_angle = if let Event::State(sample) = &event {
            sample.rest_gripper_angle
        } else {
            None
        };
        Self {
            control_group,
            event: Box::new(event),
            rest_gripper_angle,
        }
    }
}

#[cfg(test)]
#[derive(Deserialize, Serialize)]
struct ControllerEnvelope<Message> {
    instance: ControllerInstanceId,
    message: Message,
}

// CONSTRAINT: Bound allocations even when a peer sends an invalid or corrupt length.
#[cfg(test)]
const MAXIMUM_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

// CONSTRAINT: Framed send/receive perform blocking I/O and belong on transport threads, never the motor loop.
#[cfg(test)]
pub struct ControllerTransport<Stream> {
    stream: Stream,
    instance: ControllerInstanceId,
}

#[cfg(test)]
impl<Stream> ControllerTransport<Stream> {
    #[must_use]
    pub fn new(stream: Stream, instance: ControllerInstanceId) -> Self {
        Self { stream, instance }
    }
}

#[cfg(test)]
impl<Stream: Write> ControllerTransport<Stream> {
    pub fn send(&mut self, message: &ControllerMessage) -> io::Result<()> {
        let body = serde_json::to_vec(&ControllerEnvelope {
            instance: self.instance,
            message,
        })?;
        if body.len() > MAXIMUM_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Controller message is too large",
            ));
        }
        let length = u32::try_from(body.len())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.stream.write_all(&length.to_be_bytes())?;
        self.stream.write_all(&body)?;
        self.stream.flush()
    }
}

#[cfg(test)]
impl<Stream: Read> ControllerTransport<Stream> {
    pub fn receive(&mut self) -> io::Result<ControllerMessage> {
        let mut length = [0_u8; 4];
        self.stream.read_exact(&mut length)?;
        let length = u32::from_be_bytes(length) as usize;
        if length > MAXIMUM_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Controller message is too large",
            ));
        }
        let mut body = vec![0; length];
        self.stream.read_exact(&mut body)?;
        let envelope: ControllerEnvelope<ControllerMessage> = serde_json::from_slice(&body)?;
        if envelope.instance != self.instance {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Controller instance does not match the active connection",
            ));
        }
        Ok(envelope.message)
    }
}

// CONSTRAINT: Clones share one blocking connection. Closing any clone must wake
// a reader blocked on another clone. The caller authenticates the connected peer.
pub trait ControllerConnection: Send + 'static {
    fn motor_runtime_id(&self) -> Option<MotorRuntimeId> {
        None
    }

    fn send_message(
        &mut self,
        instance: ControllerInstanceId,
        message: &ControllerMessage,
    ) -> io::Result<()>;
    fn receive_message(&mut self, instance: ControllerInstanceId) -> io::Result<ControllerMessage>;
    fn duplicate(&self) -> io::Result<Self>
    where
        Self: Sized;
    fn set_controller_write_timeout(&self, timeout: Duration) -> io::Result<()>;
    fn close(&self) -> io::Result<()>;
}
