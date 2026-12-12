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
use sha2::{Digest, Sha256};
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::socket::{self, Assignment, Hello, MOTOR_PROTOCOL, Request};
use crate::controller_connection::ControllerTarget;
use crate::controller_setup::{cached_controller_model, validate_assignment};
use crate::controller_trace_shipping::keep_shipping;

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn run(
    target: &ControllerTarget,
    directory: &Path,
    shutdown: &AtomicBool,
) -> anyhow::Result<()> {
    ensure!(
        target.endpoint.uri().scheme_str() == Some("https"),
        "Fetching arm configuration requires HTTPS"
    );
    let address = socket::socket_path(directory)?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        while !shutdown.load(Ordering::Acquire) {
            let connection = tokio::select! {
                () = stopping(shutdown) => break,
                result = connect(target, directory, &address) => result,
            };
            let result = match connection {
                Ok((mut stream, cloud, assignment)) => {
                    let traces = assignment.trace_directories(directory);
                    tokio::select! {
                        result = relay(&mut stream, cloud, shutdown) => result,
                        () = keep_shipping(target.clone(), traces) => anyhow::bail!("Trace shipping stopped"),
                    }
                }
                Err(error) => Err(error),
            };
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
) -> anyhow::Result<(UnixStream, ControllerStream, Assignment)> {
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
    let mut enrollment = Sha256::new();
    enrollment.update(target.endpoint.uri().to_string());
    enrollment.update([0]);
    enrollment.update(&target.credential);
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
    )
    .await?;
    let hello = Hello {
        protocol: MOTOR_PROTOCOL,
        instance: instance.0.to_vec(),
        assignment: Assignment {
            configuration,
            enrollment: enrollment.finalize().to_vec(),
        },
    };
    let mut stream = timeout(HANDSHAKE_TIMEOUT, UnixStream::connect(address)).await??;
    timeout(HANDSHAKE_TIMEOUT, socket::send_hello(&mut stream, &hello)).await??;
    Ok((stream, cloud, hello.assignment))
}

async fn relay(
    stream: &mut UnixStream,
    cloud: ControllerStream,
    shutdown: &AtomicBool,
) -> anyhow::Result<()> {
    let ControllerStream {
        mut incoming,
        outgoing,
    } = cloud;
    let (mut feedback, mut requests) = stream.split();
    let upload = async {
        loop {
            let frame = socket::read_feedback(&mut feedback).await?;
            timeout(WRITE_TIMEOUT, outgoing.send(frame)).await??;
        }
    };
    let download = async {
        loop {
            let request = tokio::select! {
                () = stopping(shutdown) => {
                    // INVARIANT: Only an orderly controller stop requests a planned handoff.
                    // A cloud Shutdown is forwarded to the loop. A failed connection closes the socket.
                    timeout(WRITE_TIMEOUT, socket::send_request(&mut requests, Request::Detach(()))).await??;
                    return Ok::<_, anyhow::Error>(());
                }
                message = incoming.message() => message?.context("Server connection ended")?,
            };
            timeout(
                WRITE_TIMEOUT,
                socket::send_request(&mut requests, Request::Server(request)),
            )
            .await??;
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
