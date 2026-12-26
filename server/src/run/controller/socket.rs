use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use hebbian_rua_controller::controller_transport::{
    ControllerConnection, ControllerInstanceId, ControllerMessage, MotorRuntimeId,
};
use hebbian_rua_controller_cloud::{GrpcConnection, HANDSHAKE_TIMEOUT, wire};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use wire::{ControllerFrame, MotorInput, motor_input::Message};

use super::Session;
use crate::controller_setup::validate_assignment;

pub(crate) use hebbian_rua_controller_cloud::motor::MOTOR_PROTOCOL;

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
#[derive(Clone, PartialEq)]
pub(super) struct Assignment {
    pub configuration: wire::ControllerConfiguration,
    pub enrollment: [u8; 32],
}

impl Assignment {
    pub fn trace_root(&self, directory: &Path) -> PathBuf {
        use sha2::{Digest, Sha256};
        let mut key = Sha256::new();
        key.update(self.enrollment);
        key.update(&self.configuration.configuration_id);
        directory.join("traces").join(hex::encode(key.finalize()))
    }

    pub fn trace_directories(&self, directory: &Path) -> Vec<(String, PathBuf)> {
        let root = self.trace_root(directory);
        self.configuration
            .control_groups
            .iter()
            .map(|control_group| {
                let path = if self.configuration.control_groups.len() > 1 {
                    root.join(&control_group.name)
                } else {
                    root.clone()
                };
                (control_group.name.clone(), path)
            })
            .collect()
    }
}

pub(super) type Accepted = (Assignment, Session<MotorSocket>);

#[derive(Clone)]
pub(super) struct MotorService {
    pub accepted: SyncSender<Accepted>,
    pub runtime_id: MotorRuntimeId,
    pub lock: Arc<File>,
    pub admission: Arc<Semaphore>,
}

#[tonic::async_trait]
impl wire::motor_runtime_server::MotorRuntime for MotorService {
    type AttachStream = ReceiverStream<Result<ControllerFrame, Status>>;

    async fn attach(
        &self,
        request: Request<Streaming<MotorInput>>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        let mut incoming = request.into_inner();
        let first = tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming.message())
            .await
            .map_err(|_| Status::deadline_exceeded("Motor handshake timed out"))??;
        let Some(Message::Hello(hello)) = first.and_then(|input| input.message) else {
            return Err(Status::invalid_argument("Expected motor handshake"));
        };
        if hello.protocol != MOTOR_PROTOCOL {
            return Err(Status::failed_precondition(
                "Incompatible motor runtime protocol",
            ));
        }
        let instance = ControllerInstanceId(
            hello
                .instance
                .try_into()
                .map_err(|_| Status::invalid_argument("Invalid controller instance"))?,
        );
        let configuration = hello
            .configuration
            .ok_or_else(|| Status::invalid_argument("Missing assignment"))?;
        validate_assignment(&configuration)
            .map_err(|_| Status::invalid_argument("Invalid assignment"))?;
        let assignment = Assignment {
            configuration,
            enrollment: hello
                .enrollment
                .try_into()
                .map_err(|_| Status::invalid_argument("Invalid enrollment"))?,
        };
        let permit = Arc::clone(&self.admission)
            .try_acquire_owned()
            .map_err(|_| Status::already_exists("Controller already attached"))?;
        let (connection, stream) = GrpcConnection::accept(incoming, instance);
        let activation = Arc::new(AtomicBool::new(false));
        let socket = MotorSocket {
            connection,
            motor_runtime_id: self.runtime_id,
            lock: Arc::clone(&self.lock),
            activation: Arc::clone(&activation),
            deadline: None,
            readiness_stream: None,
            _permit: Some(permit),
        };
        self.accepted
            .try_send((
                assignment,
                Session {
                    instance,
                    socket,
                    activation: Some(activation),
                },
            ))
            .map_err(|_| Status::unavailable("Motor runtime unavailable"))?;
        Ok(Response::new(stream))
    }
}

pub(super) struct MotorSocket {
    connection: GrpcConnection<MotorInput, ControllerFrame>,
    motor_runtime_id: MotorRuntimeId,
    activation: Arc<AtomicBool>,
    pub deadline: Option<Instant>,
    lock: Arc<File>,
    // INVARIANT: Only the serving session owns admission. Its stop handle can
    // outlive the session while the motor loop waits for a replacement.
    _permit: Option<OwnedSemaphorePermit>,
    readiness_stream: Option<std::os::unix::net::UnixStream>,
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
        self.connection.send_message(instance, message)
    }

    fn receive_message(&mut self, instance: ControllerInstanceId) -> io::Result<ControllerMessage> {
        if !self.activation.load(Ordering::Acquire) {
            let input = self
                .connection
                .receive_frame_until(instance, self.deadline)?;
            if self.deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // INVARIANT: Only an activated worker may request a planned detach.
            if !matches!(input.message, Some(Message::Server(_))) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            match ControllerMessage::try_from(input)? {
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
                    if let Some(path) = std::env::var_os(super::health::MOTOR_READINESS_SOCKET) {
                        match std::os::unix::net::UnixStream::connect(path) {
                            Ok(stream) => self.readiness_stream = Some(stream),
                            Err(error) => tracing::warn!(%error, "Cannot signal motor readiness"),
                        }
                    }
                }
                ControllerMessage::Ready(_)
                | ControllerMessage::Request { .. }
                | ControllerMessage::Answer { .. }
                | ControllerMessage::Event(_) => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        self.connection.receive_message(instance)
    }

    fn duplicate(&self) -> io::Result<Self> {
        Ok(Self {
            connection: self.connection.duplicate()?,
            readiness_stream: None,
            _permit: None,
            motor_runtime_id: self.motor_runtime_id,
            activation: Arc::clone(&self.activation),
            deadline: self.deadline,
            lock: Arc::clone(&self.lock),
        })
    }

    fn set_controller_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.connection.set_controller_write_timeout(timeout)
    }

    fn close(&self) -> io::Result<()> {
        self.connection.close()
    }
}
