use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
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
use uuid::Uuid;

use super::socket::{self, Assignment};
use crate::controller_connection::ControllerTarget;
use crate::controller_setup::{cached_controller_model, validate_assignment};
use crate::controller_trace_shipping::keep_shipping;

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn run(
    target: &ControllerTarget,
    directory: &Path,
    shutdown: &AtomicBool,
    health_address: Option<std::net::SocketAddr>,
) -> anyhow::Result<()> {
    ensure!(
        target.endpoint.uri().scheme_str() == Some("https"),
        "Fetching arm configuration requires HTTPS"
    );
    let address = socket::socket_path(directory)?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let health = super::health::Health::listen(health_address).await?;
        while !shutdown.load(Ordering::Acquire) {
            let connection = tokio::select! {
                () = stopping(shutdown) => break,
                result = connect(target, directory, &address) => result,
            };
            let result = match connection {
                Ok((stream, cloud, assignment)) => {
                    let activated = std::sync::Arc::new(AtomicBool::new(false));
                    health.observe(Some(activated.clone()));
                    let traces = assignment.trace_directories(directory);
                    tokio::select! {
                        result = relay(stream, cloud, shutdown, &activated) => result,
                        () = keep_shipping(target.clone(), traces) => anyhow::bail!("Trace shipping stopped"),
                    }
                }
                Err(error) => Err(error),
            };
            health.observe(None);
            if let Err(error) = result {
                tracing::warn!(error = %format_args!("{error:#}"), "Controller disconnected, retrying");
            }
            tokio::select! {
                () = stopping(shutdown) => break,
                () = sleep(Duration::from_secs(1)) => {}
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
    target: &ControllerTarget,
    directory: &Path,
    address: &Path,
) -> anyhow::Result<(MotorStream, ControllerStream, Assignment)> {
    let configuration = fetch_controller_manifest(
        target.endpoint.clone(),
        &target.credential,
        CONFIGURATION_LIMIT,
    )
    .await?;
    let id = validate_assignment(&configuration)?;
    let mut cached = BTreeSet::new();
    for arm in &configuration.arms {
        let digest = arm.expected_model_digest()?;
        if cached.insert(digest) {
            cached_controller_model(
                &target.endpoint,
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
        target.endpoint.clone(),
        &target.credential,
        instance,
        configuration
            .arms
            .iter()
            .map(|arm| arm.name.clone())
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
    activated: &AtomicBool,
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
            if activating || detach {
                activated.store(activating, Ordering::Release);
            }
            if detach {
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
