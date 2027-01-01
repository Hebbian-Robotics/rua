use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use hebbian_contracts::{ControlGroupMode, MAX_LIVE_FEEDBACK_AGE, Sample};
use hebbian_rua_controller::control_link::{Link, LinkHandle};
use hebbian_rua_controller::control_loop::{Report, run_control_groups, validate_group_pacing};
use hebbian_rua_controller::controller_service::{controller_connection_closed, serve_controller};
use hebbian_rua_controller::controller_transport::{
    ControllerConnection, ControllerEvent, ControllerInstanceId, ControllerMessage,
};
use hebbian_rua_controller::plant::{CommunicationFailure, Plant};
use hebbian_rua_controller_cloud::{connect_controller, motor::ControllerUpdate, wire};
use hebbian_rua_server::controller_process::{
    ControllerExit, ENROLLED_CONTROLLER_RETRY, run_guarded_controller,
};
use uuid::Uuid;

mod health;
mod motor;
mod network;
mod socket;

pub(crate) use motor::run_motor_runtime;
pub(crate) use socket::MOTOR_PROTOCOL;

use super::shutdown_flag;
use crate::commands::ControllerArguments;
use crate::controller_backend::{
    ConfiguredPlant, HardwareGroup, PlantOptions, PlantStartup, ReadyControlGroups,
};
use crate::controller_connection::{
    ControllerTarget, claim_saved_connection, default_connection_file, pair_new_controller,
};
use crate::controller_setup::{ConfiguredControlGroup, load_control_groups};
use crate::timing::print_timing;

pub(crate) fn run_controller(arguments: ControllerArguments) -> anyhow::Result<()> {
    let ControllerArguments {
        control_groups,
        server_endpoint,
        pairing:
            crate::commands::PairingArguments {
                pair,
                pair_only,
                so101,
            },
        connection_file,
        socket_directory,
        plant_lag_seconds,
        hardware,
        managed_child,
        motor_runtime,
        health_address,
    } = arguments;
    if pair_only {
        let path = connection_file.map_or_else(default_connection_file, Ok)?;
        return pair_new_controller(
            server_endpoint.context("Pairing needs a controller endpoint")?,
            &path,
            so101.as_deref(),
        );
    }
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
    if let Some(directory) = motor_runtime {
        let _connection_lock = connection_file
            .as_deref()
            .map(|path| claim_saved_connection(path, pair, server_endpoint.clone()))
            .transpose()?;
        let address = if pair { None } else { server_endpoint };
        let target = ControllerTarget::load(address, connection_file)?;
        ensure!(
            target.binding.is_none(),
            "Enrolled robots cannot use a separate motor runtime"
        );
        ensure!(
            target.shared.is_none(),
            "The split motor service requires a network assignment"
        );
        return network::run(
            &target,
            &directory,
            shutdown_flag()?.as_ref(),
            health_address,
        );
    }
    if let Some(path) = connection_file
        .as_deref()
        .filter(|_| !managed_child && (pair || server_endpoint.is_none()))
    {
        ensure!(
            control_groups.is_empty(),
            "A saved connection uses the server's control group assignment"
        );
        let _connection_lock = claim_saved_connection(path, pair, server_endpoint)?;
        return run_enrolled(path, &plants);
    }
    let target = ControllerTarget::load(server_endpoint, connection_file)?;
    let (control_groups, plants) = if let Some(shared) = &target.shared {
        use crate::controller_connection::PlantSelection;
        ensure!(
            !hardware && plants.socket_directory.is_none(),
            "The connection file selects the controller backend"
        );
        let mut plants = plants;
        match &shared.assignment.plant {
            PlantSelection::ConfiguredHardware => plants.hardware = true,
            PlantSelection::Simulator { socket_directory } => {
                plants.socket_directory = Some(socket_directory.clone());
            }
            PlantSelection::NoPhysicsStandIn => {}
        }
        (&shared.assignment.control_groups, plants)
    } else {
        (&control_groups, plants)
    };
    let result = run_configured(control_groups, &target, &plants, managed_child);
    retry_connection(result, managed_child)
}

fn run_enrolled(connection_file: &Path, plants: &PlantOptions) -> anyhow::Result<()> {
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
    finish_controller(run_guarded_controller(&mut command, &shutdown)?)
}

fn finish_controller(outcome: ControllerExit) -> anyhow::Result<()> {
    match outcome {
        ControllerExit::Shutdown => Ok(()),
        ControllerExit::Retry => std::process::exit(ENROLLED_CONTROLLER_RETRY),
    }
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
        eprintln!("Retryable controller failure: {error:#}");
        std::process::exit(ENROLLED_CONTROLLER_RETRY);
    }
    result
}

type ControllerSocket =
    hebbian_rua_controller_cloud::GrpcConnection<wire::ServerFrame, wire::ControllerFrame>;

struct Session<Connection> {
    instance: ControllerInstanceId,
    socket: Connection,
    activation: Option<Arc<AtomicBool>>,
}

const RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn ready_for_update(sample: &Sample) -> bool {
    if sample.mode == ControlGroupMode::Disconnected {
        return sample.idle_disconnected();
    }
    matches!(
        sample.mode,
        ControlGroupMode::Holding | ControlGroupMode::Disabled
    ) && sample.active_command.is_none()
        && sample.recovery_issue.is_none()
        && sample.active_trip.is_none()
        && sample.fault.is_none()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recovery {
    Guard,
    ReconnectOnce,
    ReplaceController,
}

impl Recovery {
    fn handoff_deadline(
        self,
        error: &std::io::Error,
        control_groups: &BTreeMap<String, LinkHandle>,
        detached: Instant,
    ) -> anyhow::Result<Instant> {
        ensure!(
            self != Self::Guard && controller_connection_closed(error),
            "Controller session ended: {error}"
        );
        let planned = self == Self::ReplaceController
            && error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<ControllerUpdate>())
                .is_some()
            && control_groups.values().all(|control_group| {
                matches!(
                    control_group.current_mode(),
                    Some(
                        ControlGroupMode::Disabled
                            | ControlGroupMode::Holding
                            | ControlGroupMode::Disconnected
                    )
                )
            });
        settle_group(control_groups, detached + RECONNECT_TIMEOUT, planned)?;
        Ok(detached + RECONNECT_TIMEOUT)
    }
}

fn settle_group(
    control_groups: &BTreeMap<String, LinkHandle>,
    deadline: Instant,
    planned: bool,
) -> anyhow::Result<()> {
    std::thread::scope(|scope| {
        // ROBOT-SAFETY: Stop all control groups before waiting for any one control group to settle.
        let settling: Vec<_> = control_groups
            .iter()
            .map(|(name, control_group)| {
                (
                    name,
                    scope.spawn(move || {
                        // WHY: A disconnected bus cannot process a motion interrupt. Require
                        // a fresh idle report from the retained loop instead.
                        if planned
                            && control_group.current_mode() == Some(ControlGroupMode::Disconnected)
                        {
                            return control_group
                                .wait_for_recent_report(
                                    MAX_LIVE_FEEDBACK_AGE
                                        .min(deadline.saturating_duration_since(Instant::now())),
                                )
                                .is_some_and(|sample| sample.idle_disconnected());
                        }
                        control_group.settle_for_controller_reconnect(deadline)
                    }),
                )
            })
            .collect();
        for (name, readiness) in settling {
            ensure!(
                matches!(readiness.join(), Ok(true)),
                "Control group {name} did not settle for reconnect"
            );
        }
        Ok::<_, anyhow::Error>(())
    })
}

// INVARIANT: The same motor loop owns the group across sessions. Only the transport
// thread can attach a successor, after fencing every control group in the previous session.
struct ConnectedController<Connection> {
    control_groups: BTreeMap<String, LinkHandle>,
    stop_socket: Arc<Mutex<Connection>>,
    shutdown_requested: Arc<AtomicBool>,
}

impl<Connection: ControllerConnection> ConnectedController<Connection> {
    fn stopping(&self) -> bool {
        self.shutdown_requested.load(Ordering::Acquire)
    }

    fn serve(
        &self,
        mut session: Session<Connection>,
        mut recovery: Recovery,
        mut reconnect: impl FnMut(Instant) -> anyhow::Result<Session<Connection>>,
    ) -> anyhow::Result<()> {
        let mut pending_deadline = None;
        loop {
            let result = serve_controller(
                session.socket,
                session.instance,
                &self.control_groups,
                &self.shutdown_requested,
            );
            // ROBOT-SAFETY: Opening a socket, sending Hello or even writing Ready locally
            // cannot renew the handoff. Only the server's activation acknowledges success.
            let acknowledged = session
                .activation
                .is_some_and(|state| state.swap(false, Ordering::AcqRel));
            if self.stopping() {
                return Ok(());
            }
            let error = result
                .err()
                .ok_or_else(|| anyhow::anyhow!("Controller connection ended unexpectedly"))?;
            let detached = Instant::now();
            let mut deadline = match pending_deadline {
                // INVARIANT: A candidate cannot command motion before activation. Its
                // failure neither terminates a settled hold nor extends the deadline.
                Some(end) if !acknowledged => end,
                _ => recovery.handoff_deadline(&error, &self.control_groups, detached)?,
            };
            if recovery == Recovery::ReplaceController {
                pending_deadline = Some(deadline);
            }
            if recovery == Recovery::ReconnectOnce {
                recovery = Recovery::Guard;
            }
            if self.stopping() {
                return Ok(());
            }
            tracing::info!(%error, window_seconds = (deadline - detached).as_secs(), "Waiting for a controller session");
            session = loop {
                match reconnect(deadline) {
                    Ok(next) => break next,
                    Err(error)
                        if recovery == Recovery::ReplaceController
                            && error.downcast_ref::<std::io::Error>().is_some_and(|cause| {
                                cause.kind() == std::io::ErrorKind::TimedOut
                            }) =>
                    {
                        if self.stopping() {
                            return Ok(());
                        }
                        // ROBOT-SAFETY: Only fresh local feedback can extend a settled hold.
                        // An unavailable worker must never replay interrupted motion.
                        for (name, control_group) in &self.control_groups {
                            ensure!(
                                control_group
                                    .wait_for_recent_report(MAX_LIVE_FEEDBACK_AGE)
                                    .as_ref()
                                    .is_some_and(ready_for_update),
                                "Control group {name} lost readiness while waiting for a controller"
                            );
                        }
                        deadline = Instant::now() + RECONNECT_TIMEOUT;
                        pending_deadline = Some(deadline);
                    }
                    Err(error) => return Err(error),
                }
            };
            tracing::info!(
                elapsed_ms = detached.elapsed().as_millis(),
                "Controller reattached to motor runtime"
            );
            let mut stop_socket = self
                .stop_socket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.stopping() {
                session.socket.close()?;
                return Ok(());
            }
            *stop_socket = session.socket.duplicate()?;
        }
    }
}

fn run_supervised<Connection: ControllerConnection>(
    setups: &mut [ConfiguredPlant],
    links: &[Link],
    session: Session<Connection>,
    shutdown_requested: &Arc<AtomicBool>,
    recovery: Recovery,
    reconnect: impl FnMut(Instant) -> anyhow::Result<Session<Connection>> + Send + 'static,
) -> anyhow::Result<Vec<(String, Report)>> {
    validate_group_pacing(
        setups
            .iter()
            .map(|setup| (setup.name.as_str(), setup.plant().pacing())),
    )?;
    let control_groups = setups
        .iter()
        .zip(links)
        .map(|(setup, link)| (setup.name.clone(), link.handle()))
        .collect();
    let stop_socket = Arc::new(Mutex::new(session.socket.duplicate()?));
    let controller = ConnectedController {
        control_groups,
        stop_socket: Arc::clone(&stop_socket),
        shutdown_requested: Arc::clone(shutdown_requested),
    };
    let service = std::thread::spawn(move || {
        if let Err(error) = controller.serve(session, recovery, reconnect)
            && !controller.stopping()
        {
            // ROBOT-SAFETY: A failed handoff must leave the bus to the independent guard.
            tracing::error!(%error, "Controller session ended");
            std::process::exit(if recovery == Recovery::Guard {
                1
            } else {
                ENROLLED_CONTROLLER_RETRY
            });
        }
    });
    let reports = run_control_groups(setups, None, shutdown_requested);
    shutdown_requested.store(true, Ordering::Release);
    let _ = stop_socket
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .close();
    let _ = service.join();
    Ok(reports)
}

fn run_connected(
    setups: &mut [ConfiguredPlant],
    links: &[Link],
    target: &ControllerTarget,
    configuration_id: Uuid,
    managed: bool,
    connection: (tokio::runtime::Runtime, ControllerSocket),
    shutdown_requested: &Arc<AtomicBool>,
) -> anyhow::Result<Vec<(String, Report)>> {
    let (runtime, socket) = connection;
    let mut trace_directories = Vec::new();
    let trace_shipping = if target.endpoint.uri().scheme_str() == Some("https") {
        let control_group_count = setups.len();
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
                setup
                    .config
                    .control_group_trace_directory(&setup.name, control_group_count),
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
    let reconnect_target = target.clone();
    let handle = runtime.handle().clone();
    let control_group_names: Vec<_> = setups
        .iter()
        .map(|control_group| control_group.name.clone())
        .collect();
    let reports = run_supervised(
        setups,
        links,
        Session {
            instance: target.instance,
            socket,
            activation: None,
        },
        shutdown_requested,
        if managed {
            Recovery::ReconnectOnce
        } else {
            Recovery::Guard
        },
        move |deadline| {
            ensure!(
                reconnect_target.assignment_is_active(),
                "Controller assignment retired"
            );
            let instance = ControllerInstanceId(*Uuid::new_v4().as_bytes());
            let socket = handle.block_on(async {
                tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    connect_controller(
                        reconnect_target.endpoint.clone(),
                        &reconnect_target.credential,
                        instance,
                        control_group_names.clone(),
                        configuration_id,
                    ),
                )
                .await?
            })?;
            Ok(Session {
                instance,
                socket,
                activation: None,
            })
        },
    )?;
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
    control_groups: &[ConfiguredControlGroup],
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
        control_groups
            .iter()
            .map(|control_group| control_group.name.as_str().to_owned())
            .collect(),
        configuration_id,
    ))?;
    Ok((runtime, socket))
}

fn wait_for_hardware(
    hardware: &HardwareGroup<'_>,
    instance: ControllerInstanceId,
    socket: &mut impl ControllerConnection,
    managed: bool,
    shutdown: &AtomicBool,
) -> anyhow::Result<Option<ReadyControlGroups>> {
    while !shutdown.load(Ordering::Acquire) {
        match hardware.open() {
            Ok(setups) => return Ok(Some(setups)),
            Err(error) if managed && error.is::<CommunicationFailure>() => {
                let event = hebbian_contracts::Event::ControllerUnavailable {
                    reason: format!("Waiting for motor feedback: {error:#}"),
                };
                // CONSTRAINT: The startup report describes the group and is routed through one assigned control group.
                socket
                    .send_message(
                        instance,
                        &ControllerMessage::Event(ControllerEvent::new(
                            hardware.report_control_group.to_owned(),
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
    control_group_arguments: &[(String, PathBuf)],
    target: &ControllerTarget,
    plants: &PlantOptions,
    managed: bool,
) -> anyhow::Result<()> {
    let shutdown_requested = shutdown_flag()?;
    if target.binding.is_some() {
        ensure!(
            control_group_arguments.is_empty()
                && !plants.hardware
                && plants.socket_directory.is_none(),
            "The enrolled robot selects its controller backend and assignment"
        );
    }
    let downloaded = if control_group_arguments.is_empty() {
        ensure!(
            target.endpoint.uri().scheme_str() == Some("https"),
            "Fetching control group configuration requires HTTPS"
        );
        let downloaded = crate::controller_setup::download_control_groups(
            &target.endpoint,
            &target.credential,
            target.binding.as_ref(),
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
        None => hebbian_rua_server::controller_bootstrap::local_configuration_id(
            control_group_arguments,
        )?,
    };
    let control_groups = load_control_groups(
        downloaded
            .as_ref()
            .map_or(control_group_arguments, |bundle| {
                bundle.control_groups.as_slice()
            }),
    )?;
    let startup = plants.prepare(&control_groups, downloaded.is_some(), || {
        shutdown_requested.load(Ordering::Acquire) || !target.assignment_is_active()
    })?;
    // INVARIANT: Simulator sockets are ready before connecting. Hardware waits
    // for a live connection so a managed controller can report startup failures.
    ensure!(
        target.assignment_is_active(),
        "Controller assignment retired"
    );
    let (runtime, mut socket) = connect_for_startup(target, &control_groups, configuration_id)?;
    let setups_and_links = match startup {
        PlantStartup::Ready(setups) => setups,
        PlantStartup::Hardware(hardware) => {
            let Some(setups) = wait_for_hardware(
                &hardware,
                target.instance,
                &mut socket,
                managed,
                &shutdown_requested,
            )?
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
    setups: Vec<ConfiguredPlant>,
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
