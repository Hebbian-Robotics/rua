use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use hebbian_contracts::Backoff;
use hebbian_rua_controller::controller_transport::ControllerInstanceId;
use hebbian_rua_controller_cloud::{
    CONFIGURATION_LIMIT, ControllerStream, HANDSHAKE_TIMEOUT, attach_controller,
    fetch_controller_manifest,
};
use hebbian_rua_controller_cloud::{
    motor::{MotorStream, attach_motor, motor_enrollment},
    wire::{self, MotorInput, motor_input::Message},
};
use tokio::time::{sleep, timeout};
use tonic::transport::Channel;
use uuid::Uuid;

use super::socket::{self, Assignment};
use crate::controller_connection::ControllerTarget;
use crate::controller_setup::{cached_controller_model, validate_assignment};
use crate::controller_trace_shipping::keep_shipping;

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
enum RecoveryCause {
    Authorization,
    Assignment,
    Connection,
}

fn recovery_cause(error: &anyhow::Error) -> RecoveryCause {
    use tonic::Code;
    match error
        .downcast_ref::<tonic::Status>()
        .map(tonic::Status::code)
    {
        Some(Code::Unauthenticated | Code::PermissionDenied) => RecoveryCause::Authorization,
        Some(Code::InvalidArgument | Code::FailedPrecondition | Code::NotFound) => {
            RecoveryCause::Assignment
        }
        _ => RecoveryCause::Connection,
    }
}

pub(super) fn run(
    target: &ControllerTarget,
    directory: &Path,
    shutdown: &AtomicBool,
    health_address: Option<std::net::SocketAddr>,
) -> anyhow::Result<()> {
    ensure!(
        target.endpoint.uri().scheme_str() == Some("https"),
        "Fetching control group configuration requires HTTPS"
    );
    let address = socket::socket_path(directory)?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let activated = super::health::listen(health_address).await?;
        let channel = hebbian_rua_controller_cloud::controller_channel(target.endpoint.clone());
        let mut delays = Backoff::starting_at(Duration::from_millis(500), Duration::from_secs(10));
        let mut disconnected_since = tokio::time::Instant::now();
        while !shutdown.load(Ordering::Acquire) {
            let connection = tokio::select! {
                () = stopping(shutdown) => break,
                result = connect(&channel, target, directory, &address) => result,
            };
            let result = match connection {
                Ok((stream, cloud, assignment)) => {
                    let traces = assignment.trace_directories(directory);
                    *activated.trace_directories.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(traces.clone());
                    tokio::select! {
                        result = relay(stream, cloud, shutdown, &activated, disconnected_since) => result,
                        () = keep_shipping(target.clone(), traces) => anyhow::bail!("Trace shipping stopped"),
                    }
                }
                Err(error) => Err(error),
            };
            if activated.disconnect() {
                delays.reset();
                disconnected_since = tokio::time::Instant::now();
            }
            let Err(error) = result else { break };
            let cause = recovery_cause(&error);
            let delay = match cause {
                RecoveryCause::Authorization | RecoveryCause::Assignment => Duration::from_secs(30),
                RecoveryCause::Connection => delays.next_delay(),
            };
            tracing::warn!(?cause, retry_ms = delay.as_millis(), error = %format_args!("{error:#}"), "Controller disconnected, retrying");
            tokio::select! {
                () = stopping(shutdown) => break,
                () = sleep(delay) => {}
            }
        }
        Ok(())
    })
}

async fn stopping(shutdown: &AtomicBool) {
    while !shutdown.load(Ordering::Acquire) {
        sleep(Duration::from_millis(50)).await;
    }
}

async fn connect(
    channel: &Channel,
    target: &ControllerTarget,
    directory: &Path,
    address: &Path,
) -> anyhow::Result<(MotorStream, ControllerStream, Assignment)> {
    let configuration =
        fetch_controller_manifest(channel.clone(), &target.credential, CONFIGURATION_LIMIT).await?;
    let id = validate_assignment(&configuration)?;
    let mut cached = BTreeSet::new();
    for control_group in &configuration.control_groups {
        let digest = control_group.expected_model_digest()?;
        if cached.insert(digest) {
            cached_controller_model(
                channel,
                &target.credential,
                &directory.join("models"),
                digest,
            )
            .await?;
        }
    }
    let enrollment = motor_enrollment(&target.endpoint, &target.credential);
    let instance = ControllerInstanceId(*Uuid::new_v4().as_bytes());
    let cloud = attach_controller(
        channel.clone(),
        &target.credential,
        instance,
        configuration
            .control_groups
            .iter()
            .map(|control_group| control_group.name.clone())
            .collect(),
        id,
        crate::host_identity::local_board_serial().map(|serial| serial.to_string()),
    )
    .await?;
    let assignment = Assignment {
        configuration,
        enrollment,
    };
    let stream = timeout(
        HANDSHAKE_TIMEOUT,
        attach_motor(
            address,
            instance,
            assignment.configuration.clone(),
            enrollment,
        ),
    )
    .await??;
    Ok((stream, cloud, assignment))
}

async fn relay(
    stream: MotorStream,
    cloud: ControllerStream,
    shutdown: &AtomicBool,
    activated: &super::health::Health,
    disconnected_since: tokio::time::Instant,
) -> anyhow::Result<()> {
    let ControllerStream {
        mut incoming,
        outgoing,
    } = cloud;
    let MotorStream {
        mut feedback,
        requests,
    } = stream;
    let upload = async {
        loop {
            let frame = feedback
                .message()
                .await?
                .context("Motor runtime disconnected")?;
            timeout(WRITE_TIMEOUT, outgoing.send(frame)).await??;
        }
    };
    let download = async {
        loop {
            let message = tokio::select! {
                // INVARIANT: Only an orderly controller stop requests a planned handoff.
                // A cloud shutdown is forwarded unchanged. Stream loss is a crash.
                () = stopping(shutdown) => Message::Detach(wire::MotorDetach {}),
                frame = incoming.message() => Message::Server(frame?.context("Server connection ended")?),
            };
            let activating = matches!(
                &message,
                Message::Server(wire::ServerFrame {
                    message: Some(wire::server_frame::Message::Activated(_))
                })
            );
            let detach = matches!(message, Message::Detach(_));
            let input = MotorInput {
                message: Some(message),
            };
            timeout(WRITE_TIMEOUT, requests.send(input)).await??;
            if activating {
                activated.activate(disconnected_since.elapsed());
                tracing::info!(
                    recovery_ms = disconnected_since.elapsed().as_millis(),
                    "Controller activated"
                );
            }
            if detach {
                activated.disconnect();
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    tokio::pin!(upload);
    tokio::select! {
        result = &mut upload => result,
        result = download => {
            result?;
            // WHY: Keep reading until the motor loop processes the detach. Closing the
            // socket first can make a simultaneous feedback write look like a crash.
            let _ = timeout(WRITE_TIMEOUT, upload).await;
            Ok(())
        }
    }
}
