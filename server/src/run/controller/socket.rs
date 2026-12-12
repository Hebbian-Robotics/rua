use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use hebbian_rua_controller::controller_transport::{
    ControllerConnection, ControllerInstanceId, ControllerMessage, MotorRuntimeId,
};
use hebbian_rua_controller_cloud::{CONFIGURATION_LIMIT, wire};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::Session;
use crate::controller_setup::validate_assignment;

// INVARIANT: Change this when the local handshake, controller frames or their semantics diverge.
pub(crate) const MOTOR_PROTOCOL: u32 = 1;
const FRAME_LIMIT: usize = 4 * 1024 * 1024;

pub(super) fn socket_path(directory: &Path) -> anyhow::Result<PathBuf> {
    let metadata = directory
        .symlink_metadata()
        .context("Open motor runtime directory")?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.permissions().mode() & 0o777 == 0o700,
        "The motor runtime directory must be private to this user (mode 0700)"
    );
    Ok(directory.join("motor.sock"))
}

// WHY: The worker authenticates to the server first. Neither credentials nor client-supplied
// filesystem paths cross this socket. Models are content addressed and checked again on load.
#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct Assignment {
    #[prost(message, required, tag = "1")]
    pub configuration: wire::ControllerConfiguration,
    #[prost(bytes = "vec", tag = "2")]
    pub enrollment: Vec<u8>,
}

impl Assignment {
    pub fn trace_root(&self, directory: &Path) -> PathBuf {
        use sha2::{Digest, Sha256};
        let mut key = Sha256::new();
        key.update(&self.enrollment);
        key.update(&self.configuration.configuration_id);
        directory
            .join("traces")
            .join(format!("{:x}", key.finalize()))
    }

    pub fn trace_directories(&self, directory: &Path) -> Vec<(String, PathBuf)> {
        let root = self.trace_root(directory);
        self.configuration
            .arms
            .iter()
            .map(|arm| {
                let path = if self.configuration.arms.len() > 1 {
                    root.join(&arm.name)
                } else {
                    root.clone()
                };
                (arm.name.clone(), path)
            })
            .collect()
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct Hello {
    #[prost(uint32, tag = "1")]
    pub protocol: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub instance: Vec<u8>,
    #[prost(message, required, tag = "3")]
    pub assignment: Assignment,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct Input {
    #[prost(oneof = "Request", tags = "1, 2")]
    pub request: Option<Request>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub(super) enum Request {
    #[prost(message, tag = "1")]
    Server(wire::ServerFrame),
    #[prost(message, tag = "2")]
    Detach(()),
}

fn length(size: u32, limit: usize) -> io::Result<usize> {
    let size = size as usize;
    if size == 0 || size > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid motor frame size",
        ));
    }
    Ok(size)
}

fn encode(message: &impl Message, limit: usize) -> io::Result<Vec<u8>> {
    let size = u32::try_from(message.encoded_len()).map_err(io::Error::other)?;
    let mut bytes = Vec::with_capacity(4 + length(size, limit)?);
    bytes.extend_from_slice(&size.to_be_bytes());
    message.encode(&mut bytes)?;
    Ok(bytes)
}

struct HandshakeReader<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl Read for HandshakeReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(bytes)
    }
}

fn read_frame<T: Message + Default>(stream: &mut impl Read, limit: usize) -> io::Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let mut bytes = vec![0; length(u32::from_be_bytes(header), limit)?];
    stream.read_exact(&mut bytes)?;
    Ok(T::decode(bytes.as_slice())?)
}

pub(super) async fn read_feedback(
    stream: &mut (impl AsyncReadExt + Unpin),
) -> io::Result<wire::ControllerFrame> {
    let mut bytes = vec![0; length(stream.read_u32().await?, FRAME_LIMIT)?];
    stream.read_exact(&mut bytes).await?;
    Ok(wire::ControllerFrame::decode(bytes.as_slice())?)
}

pub(super) async fn send_hello(
    stream: &mut tokio::net::UnixStream,
    hello: &Hello,
) -> io::Result<()> {
    stream.write_all(&encode(hello, CONFIGURATION_LIMIT)?).await
}

pub(super) async fn send_request(
    stream: &mut (impl AsyncWriteExt + Unpin),
    request: Request,
) -> io::Result<()> {
    let input = Input {
        request: Some(request),
    };
    stream.write_all(&encode(&input, FRAME_LIMIT)?).await
}

pub(super) struct MotorSocket {
    stream: UnixStream,
    motor_runtime_id: MotorRuntimeId,
    instance: ControllerInstanceId,
    activation: Arc<AtomicBool>,
    deadline: Option<Instant>,
    lock: Arc<File>,
}

pub(super) fn handshake(
    mut stream: UnixStream,
    motor_runtime_id: MotorRuntimeId,
    lock: Arc<File>,
    deadline: Option<Instant>,
    timeout: Duration,
) -> anyhow::Result<(Assignment, Session<MotorSocket>)> {
    // CONSTRAINT: Accepted sockets can inherit the listener's nonblocking mode on macOS.
    stream.set_nonblocking(false)?;
    let mut reader = HandshakeReader {
        stream: &mut stream,
        deadline: Instant::now() + timeout,
    };
    let hello: Hello = read_frame(&mut reader, CONFIGURATION_LIMIT)?;
    stream.set_read_timeout(None)?;
    ensure!(
        hello.protocol == MOTOR_PROTOCOL,
        "Incompatible motor runtime protocol"
    );
    ensure!(
        hello.assignment.enrollment.len() == 32,
        "Invalid controller enrollment"
    );
    validate_assignment(&hello.assignment.configuration)?;
    let instance = ControllerInstanceId(*uuid::Uuid::from_slice(&hello.instance)?.as_bytes());
    let activation = Arc::new(AtomicBool::new(false));
    let socket = MotorSocket {
        stream,
        motor_runtime_id,
        instance,
        activation: Arc::clone(&activation),
        deadline,
        lock,
    };
    Ok((
        hello.assignment,
        Session {
            instance,
            socket,
            activation: Some(activation),
        },
    ))
}

#[derive(Debug)]
pub(super) struct ControllerUpdate;

impl std::fmt::Display for ControllerUpdate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Controller requested an update")
    }
}
impl std::error::Error for ControllerUpdate {}

impl MotorSocket {
    fn check_instance(&self, instance: ControllerInstanceId) -> io::Result<()> {
        if instance != self.instance {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Wrong controller instance",
            ));
        }
        Ok(())
    }
}

impl ControllerConnection for MotorSocket {
    fn motor_runtime_id(&self) -> Option<MotorRuntimeId> {
        Some(self.motor_runtime_id)
    }

    fn send_message(
        &mut self,
        instance: ControllerInstanceId,
        message: &ControllerMessage,
    ) -> io::Result<()> {
        self.check_instance(instance)?;
        let frame = wire::ControllerFrame::try_from(message)?;
        self.stream.write_all(&encode(&frame, FRAME_LIMIT)?)
    }

    fn receive_message(&mut self, instance: ControllerInstanceId) -> io::Result<ControllerMessage> {
        self.check_instance(instance)?;
        if !self.activation.load(Ordering::Acquire) {
            let input: Input = if let Some(deadline) = self.deadline {
                let mut reader = HandshakeReader {
                    stream: &mut self.stream,
                    deadline,
                };
                let frame = read_frame(&mut reader, FRAME_LIMIT)?;
                self.stream.set_read_timeout(None)?;
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                frame
            } else {
                read_frame(&mut self.stream, FRAME_LIMIT)?
            };
            let Some(Request::Server(frame)) = input.request else {
                return Err(io::ErrorKind::BrokenPipe.into());
            };
            match ControllerMessage::try_from(frame)? {
                ControllerMessage::Shutdown => return Ok(ControllerMessage::Shutdown),
                ControllerMessage::Activated(attachment) => {
                    // INVARIANT: A deployment must obtain this server-issued receipt
                    // independently on the host, from the owner of the live lock.
                    let receipt = format!(
                        "{} {}\n",
                        uuid::Uuid::from_bytes(self.motor_runtime_id.0),
                        uuid::Uuid::from_bytes(attachment.0)
                    );
                    self.lock.write_all_at(receipt.as_bytes(), 0)?;
                    self.activation.store(true, Ordering::Release);
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        let input: Input = read_frame(&mut self.stream, FRAME_LIMIT)?;
        match input.request {
            Some(Request::Server(frame)) => frame.try_into(),
            Some(Request::Detach(())) => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, ControllerUpdate))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected motor runtime request",
            )),
        }
    }

    fn duplicate(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            motor_runtime_id: self.motor_runtime_id,
            instance: self.instance,
            activation: Arc::clone(&self.activation),
            deadline: self.deadline,
            lock: Arc::clone(&self.lock),
        })
    }

    fn set_controller_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.stream.set_write_timeout(Some(timeout))
    }

    fn close(&self) -> io::Result<()> {
        self.stream.shutdown(Shutdown::Both)
    }
}
