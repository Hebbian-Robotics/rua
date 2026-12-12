use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::ensure;
use hebbian_rua_controller::control_link::{Link, LinkHandle};
use hebbian_rua_controller::control_loop::{Report, run_arms, validate_group_pacing};
use hebbian_rua_controller::controller_service::{
    ControllerConnection, controller_connection_closed, serve_controller,
};
use hebbian_rua_controller::controller_transport::{
    ControllerEvent, ControllerInstanceId, ControllerMessage,
};
use hebbian_rua_controller::plant::{CommunicationFailure, Plant};
use hebbian_rua_server::controller_grpc::{connect_controller, wire};
use hebbian_rua_server::controller_process::{
    ENROLLED_CONTROLLER_RETRY, supervise_enrolled_controller,
};
use uuid::Uuid;

use super::shutdown_flag;
use crate::commands::ControllerArguments;
use crate::controller_backend::{
    ControllerArm, HardwareGroup, PlantOptions, PlantStartup, ReadyArms,
};
use crate::controller_connection::{
    ControllerTarget, claim_saved_connection, default_connection_file,
};
use crate::controller_setup::{ConfiguredArm, load_arms};
use crate::timing::print_timing;

pub(crate) fn run_controller(arguments: ControllerArguments) -> anyhow::Result<()> {
    let ControllerArguments {
        arms,
        server_endpoint,
        pair,
        connection_file,
        server_pid,
        instance,
        socket_directory,
        plant_lag_seconds,
        hardware,
        managed_child,
    } = arguments;
    ensure!(
        plant_lag_seconds.is_finite() && plant_lag_seconds > 0.0,
        "--plant-lag-seconds must be positive"
    );
    let plants = PlantOptions {
        hardware,
        socket_directory,
        plant_lag_seconds,
    };
    let connection_file = if pair || server_endpoint.is_none() {
        Some(connection_file.map_or_else(default_connection_file, Ok)?)
    } else {
        connection_file
    };
    if let Some(path) = connection_file
        .as_deref()
        .filter(|_| !managed_child && (pair || server_endpoint.is_none()))
    {
        ensure!(
            arms.is_empty() && server_pid.is_none() && instance.is_none(),
            "A saved connection uses the server's arm assignment"
        );
        let _connection_lock = claim_saved_connection(path, pair, server_endpoint)?;
        return supervise_enrolled(path, &plants);
    }
    let target = ControllerTarget::load(server_endpoint, instance, connection_file)?;
    let result = run_configured(&arms, &target, server_pid, &plants, managed_child);
    retry_connection(result, managed_child)
}

fn supervise_enrolled(connection_file: &Path, plants: &PlantOptions) -> anyhow::Result<()> {
    let shutdown = shutdown_flag()?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .arg("controller")
        .arg("--managed-child")
        .arg("--connection-file")
        .arg(connection_file)
        .arg("--plant-lag-seconds")
        .arg(plants.plant_lag_seconds.to_string());
    if let Some(directory) = &plants.socket_directory {
        command.arg("--socket-directory").arg(directory);
    }
    if plants.hardware {
        command.arg("--hardware");
    }
    supervise_enrolled_controller(&mut command, &shutdown)
}

#[derive(Debug)]
struct StartupReportInterrupted;

impl std::fmt::Display for StartupReportInterrupted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Lost the server connection while reporting controller startup")
    }
}

fn startup_report_error(error: std::io::Error) -> anyhow::Error {
    if controller_connection_closed(&error) || error.kind() == std::io::ErrorKind::TimedOut {
        anyhow::Error::new(error).context(StartupReportInterrupted)
    } else {
        error.into()
    }
}

fn is_retryable_startup_failure(error: &anyhow::Error) -> bool {
    error.is::<crate::controller_setup::MissingUsbAdapter>()
        || error.is::<CommunicationFailure>()
        || error.is::<StartupReportInterrupted>()
        || error.is::<tonic::transport::Error>()
        || error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<tonic::Status>().is_some_and(|status| {
            matches!(
                status.code(),
                tonic::Code::Unavailable
                    | tonic::Code::DeadlineExceeded
                    | tonic::Code::AlreadyExists
                    | tonic::Code::Aborted
            )
        })
}

fn retry_connection(result: anyhow::Result<()>, managed: bool) -> anyhow::Result<()> {
    if let Err(error) = &result
        && managed
        && is_retryable_startup_failure(error)
    {
        eprintln!("Controller will retry: {error:#}");
        std::process::exit(ENROLLED_CONTROLLER_RETRY);
    }
    result
}

type ControllerSocket =
    hebbian_rua_controller_cloud::GrpcConnection<wire::ServerFrame, wire::ControllerFrame>;

struct ConnectedController {
    target: ControllerTarget,
    arms: BTreeMap<String, LinkHandle>,
    configuration_id: Uuid,
    managed: bool,
    runtime: tokio::runtime::Handle,
    stop_socket: Arc<Mutex<ControllerSocket>>,
    shutting_down: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
}

impl ConnectedController {
    fn stopping(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
            || self.shutdown_requested.load(Ordering::Acquire)
    }

    fn serve(self, socket: ControllerSocket) {
        let result = serve_controller(
            socket,
            self.target.instance,
            &self.arms,
            &self.shutdown_requested,
        );
        if self.stopping() {
            return;
        }
        tracing::error!(?result, "Server connection lost");
        let result = match result {
            Err(error) if self.managed && controller_connection_closed(&error) => {
                self.reconnect_while_holding()
            }
            _ => self.exit_to_guard(),
        };
        if !self.stopping() {
            tracing::warn!(?result, "Powered reconnect ended");
            self.exit_to_guard();
        }
    }

    fn reconnect_while_holding(&self) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        std::thread::scope(|scope| {
            // ROBOT-SAFETY: Stop all arms before waiting for any one arm to settle.
            let settling: Vec<_> = self
                .arms
                .iter()
                .map(|(name, arm)| {
                    (
                        name,
                        scope.spawn(move || arm.settle_for_controller_reconnect(deadline)),
                    )
                })
                .collect();
            for (name, readiness) in settling {
                ensure!(
                    matches!(readiness.join(), Ok(true)),
                    "Arm {name} did not settle for reconnect"
                );
            }
            Ok::<_, anyhow::Error>(())
        })?;
        let reconnect_instance = ControllerInstanceId(*Uuid::new_v4().as_bytes());
        let socket = self.runtime.block_on(async {
            tokio::time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                connect_controller(
                    self.target.endpoint.clone(),
                    &self.target.credential,
                    reconnect_instance,
                    self.arms.keys().cloned().collect(),
                    self.configuration_id,
                ),
            )
            .await?
        })?;
        {
            let mut stop_socket = self
                .stop_socket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.stopping() {
                socket.close()?;
                return Ok(());
            }
            *stop_socket = socket.duplicate()?;
        }
        serve_controller(
            socket,
            reconnect_instance,
            &self.arms,
            &self.shutdown_requested,
        )?;
        Ok(())
    }

    fn exit_to_guard(&self) -> ! {
        // ROBOT-SAFETY: The guard takes over after the controller exits.
        std::process::exit(if self.managed {
            ENROLLED_CONTROLLER_RETRY
        } else {
            1
        });
    }
}

fn run_connected(
    setups: &mut [ControllerArm],
    links: &[Link],
    target: &ControllerTarget,
    configuration_id: Uuid,
    managed: bool,
    connection: (tokio::runtime::Runtime, ControllerSocket),
    shutdown_requested: &Arc<AtomicBool>,
) -> anyhow::Result<Vec<(String, Report)>> {
    validate_group_pacing(
        setups
            .iter()
            .map(|setup| (setup.name.as_str(), setup.plant().pacing())),
    )?;
    let (runtime, socket) = connection;
    let arms: BTreeMap<String, LinkHandle> = setups
        .iter()
        .zip(links)
        .map(|(setup, link)| (setup.name.clone(), link.handle()))
        .collect();
    let stop_socket = Arc::new(Mutex::new(socket.duplicate()?));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let session = ConnectedController {
        target: target.clone(),
        arms,
        configuration_id,
        managed,
        runtime: runtime.handle().clone(),
        stop_socket: Arc::clone(&stop_socket),
        shutting_down: Arc::clone(&shutting_down),
        shutdown_requested: Arc::clone(shutdown_requested),
    };
    let service = std::thread::spawn(move || session.serve(socket));
    let mut trace_directories = Vec::new();
    let trace_shipping = if target.endpoint.uri().scheme_str() == Some("https") {
        let arm_count = setups.len();
        for setup in &mut *setups {
            let directory = crate::controller_trace_shipping::spool(
                target,
                Path::new(&setup.config.trace_directory),
                &setup.name,
            );
            setup
                .config
                .set_trace_directory(directory.to_string_lossy().into_owned());
            trace_directories.push((
                setup.name.clone(),
                setup.config.arm_trace_directory(&setup.name, arm_count),
            ));
        }
        Some(
            runtime.spawn(crate::controller_trace_shipping::keep_shipping(
                target.clone(),
                trace_directories.clone(),
            )),
        )
    } else {
        None
    };
    let reports = run_arms(setups, None, shutdown_requested);
    shutting_down.store(true, Ordering::Release);
    let _ = stop_socket
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .close();
    let _ = service.join();
    if let Some(trace_shipping) = trace_shipping {
        trace_shipping.abort();
        runtime.block_on(async {
            let _ = trace_shipping.await;
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                hebbian_rua_server::controller_grpc::ship_controller_traces(
                    &target.endpoint,
                    &target.credential,
                    &trace_directories,
                ),
            )
            .await;
        });
    }
    Ok(reports)
}

fn connect_for_startup(
    target: &ControllerTarget,
    arms: &[ConfiguredArm],
    configuration_id: Uuid,
) -> anyhow::Result<(tokio::runtime::Runtime, ControllerSocket)> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let socket = runtime.block_on(connect_controller(
        target.endpoint.clone(),
        &target.credential,
        target.instance,
        arms.iter()
            .map(|arm| arm.name.as_str().to_owned())
            .collect(),
        configuration_id,
    ))?;
    Ok((runtime, socket))
}

fn wait_for_hardware(
    hardware: &HardwareGroup<'_>,
    target: &ControllerTarget,
    socket: &mut ControllerSocket,
    managed: bool,
    shutdown: &AtomicBool,
) -> anyhow::Result<Option<ReadyArms>> {
    while !shutdown.load(Ordering::Acquire) {
        match hardware.open() {
            Ok(setups) => return Ok(Some(setups)),
            Err(error) if managed && error.is::<CommunicationFailure>() => {
                let event = hebbian_contracts::Event::ControllerUnavailable {
                    reason: format!("Waiting for motor feedback: {error:#}"),
                };
                // CONSTRAINT: The startup report describes the group and is routed through one assigned arm.
                socket
                    .send_message(
                        target.instance,
                        &ControllerMessage::Event(ControllerEvent::new(
                            hardware.report_arm.to_owned(),
                            event,
                        )),
                    )
                    .map_err(startup_report_error)?;
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn run_configured(
    arm_arguments: &[(String, PathBuf)],
    target: &ControllerTarget,
    server_pid: Option<u32>,
    plants: &PlantOptions,
    managed: bool,
) -> anyhow::Result<()> {
    let shutdown_requested = shutdown_flag()?;
    let downloaded = if arm_arguments.is_empty() {
        ensure!(
            target.endpoint.uri().scheme_str() == Some("https"),
            "Fetching arm configuration requires HTTPS"
        );
        let downloaded = crate::controller_setup::download_arms(
            &target.endpoint,
            &target.credential,
            managed.then_some(shutdown_requested.as_ref()),
        );
        if shutdown_requested.load(Ordering::Acquire) {
            return Ok(());
        }
        Some(downloaded?)
    } else {
        None
    };
    let configuration_id = match &downloaded {
        Some(bundle) => bundle.id,
        None => hebbian_rua_server::controller_bootstrap::local_configuration_id(arm_arguments)?,
    };
    let arms = load_arms(
        downloaded
            .as_ref()
            .map_or(arm_arguments, |bundle| bundle.arms.as_slice()),
    )?;
    let startup = plants.prepare(&arms, downloaded.is_some(), || {
        shutdown_requested.load(Ordering::Acquire)
            || server_pid.is_some_and(|pid| std::os::unix::process::parent_id() != pid)
    })?;
    // INVARIANT: Simulator sockets are ready before connecting. Hardware waits
    // for a live connection so a managed controller can report startup failures.
    let (runtime, mut socket) = connect_for_startup(target, &arms, configuration_id)?;
    let setups_and_links = match startup {
        PlantStartup::Ready(setups) => setups,
        PlantStartup::Hardware(hardware) => {
            let Some(setups) =
                wait_for_hardware(&hardware, target, &mut socket, managed, &shutdown_requested)?
            else {
                return Ok(());
            };
            setups
        }
    };
    let (mut setups, links): (Vec<_>, Vec<_>) = setups_and_links.into_iter().unzip();
    let reports = run_connected(
        &mut setups,
        &links,
        target,
        configuration_id,
        managed,
        (runtime, socket),
        &shutdown_requested,
    )?;
    report_controller_shutdown(setups, links, &reports);
    Ok(())
}

fn report_controller_shutdown(
    setups: Vec<ControllerArm>,
    links: Vec<Link>,
    reports: &[(String, Report)],
) {
    for ((setup, link), (name, report)) in setups.into_iter().zip(links).zip(reports) {
        print_timing(name, report, setup.plant().bus_timing());
        link.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind, Write};
    use std::os::unix::net::UnixStream;

    #[test]
    fn a_disconnected_startup_report_retries_and_keeps_the_transport_diagnostic() {
        let (mut controller, server) = UnixStream::pair().unwrap();
        drop(server);
        let write_error = controller.write_all(b"startup").unwrap_err();
        let diagnostic = write_error.to_string();
        let failure = startup_report_error(write_error);
        assert!(is_retryable_startup_failure(&failure));
        assert!(format!("{failure:#}").contains(&diagnostic));
    }

    #[test]
    fn only_transport_interruptions_while_reporting_startup_trigger_a_retry() {
        for (kind, retry) in [
            (ErrorKind::BrokenPipe, true),
            (ErrorKind::TimedOut, true),
            (ErrorKind::ConnectionReset, true),
            (ErrorKind::UnexpectedEof, true),
            (ErrorKind::InvalidData, false),
            (ErrorKind::PermissionDenied, false),
        ] {
            let report_failure = startup_report_error(Error::from(kind));
            assert_eq!(
                is_retryable_startup_failure(&report_failure),
                retry,
                "{kind:?}"
            );
            let unrelated = anyhow::Error::new(Error::from(kind));
            assert!(!is_retryable_startup_failure(&unrelated), "{kind:?}");
        }
    }
}
