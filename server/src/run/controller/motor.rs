use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use hebbian_rua_controller::controller_transport::MotorRuntimeId;
use hebbian_rua_controller_cloud::{
    CONFIGURATION_LIMIT, motor::MOTOR_FRAME_LIMIT, wire::motor_runtime_server::MotorRuntimeServer,
};
use hebbian_rua_server::controller_process::{
    ControllerExit, ENROLLED_CONTROLLER_RETRY, run_guarded_controller,
    supervise_enrolled_controller,
};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;

use super::socket::{self, Accepted, MotorService};
use super::{
    PlantOptions, PlantStartup, Recovery, load_arms, report_controller_shutdown, retry_connection,
    run_supervised, shutdown_flag, wait_for_hardware,
};
use crate::controller_setup::{DEFAULT_STAND_IN_LAG_SECONDS, install_cached_assignment};

const ACCEPT_INTERVAL: Duration = Duration::from_millis(20);

pub(crate) fn run_motor_runtime(
    directory: PathBuf,
    hardware: bool,
    managed_child: bool,
    external_supervisor: bool,
    health_address: Option<std::net::SocketAddr>,
) -> anyhow::Result<()> {
    let shutdown = shutdown_flag()?;
    let address = socket::socket_path(&directory)?;
    if managed_child {
        return retry_connection(run_owner(&directory, &address, hardware, &shutdown), true);
    }
    let mut command =
        std::process::Command::new(hebbian_rua_controller::running_executable_for_child()?);
    command
        .env_remove("RUA_MOTOR_EXTERNAL_SUPERVISOR")
        .args(["motor-runtime", "--managed-child", "--directory"])
        .arg(directory);
    if hardware {
        command.arg("--hardware");
    }
    command.env_remove(super::health::MOTOR_READINESS_SOCKET);
    let probes = if let Some(address) = health_address {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let directory = runtime.block_on(super::health::supervise_motor(address, &mut command))?;
        Some((runtime, directory))
    } else {
        None
    };
    if !external_supervisor {
        return supervise_enrolled_controller(&mut command, &shutdown);
    }
    let outcome = run_guarded_controller(&mut command, &shutdown)?;
    drop(probes);
    match outcome {
        ControllerExit::Shutdown => Ok(()),
        ControllerExit::Retry => std::process::exit(ENROLLED_CONTROLLER_RETRY),
    }
}

struct Listener {
    incoming: mpsc::Receiver<Accepted>,
    _runtime: tokio::runtime::Runtime,
}

impl Listener {
    fn bind(address: &Path) -> anyhow::Result<Self> {
        let lock = File::options()
            .create(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .truncate(false)
            .write(true)
            .open(address.with_extension("lock"))?;
        lock.try_lock()
            .context("Another motor runtime owns this directory")?;
        lock.set_len(0)?;
        match address.symlink_metadata() {
            Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(address)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => anyhow::bail!("The motor socket path is occupied"),
            Err(error) => return Err(error.into()),
        }
        let socket = UnixListener::bind(address)?;
        fs::set_permissions(address, fs::Permissions::from_mode(0o600))?;
        socket.set_nonblocking(true)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let (accepted, incoming) = mpsc::sync_channel(1);
        let service = MotorRuntimeServer::new(MotorService {
            runtime_id: MotorRuntimeId(*uuid::Uuid::new_v4().as_bytes()),
            lock: Arc::new(lock),
            admission: Arc::new(tokio::sync::Semaphore::new(1)),
            accepted,
        })
        .max_decoding_message_size(CONFIGURATION_LIMIT)
        .max_encoding_message_size(MOTOR_FRAME_LIMIT);
        let listener = {
            let _entered = runtime.enter();
            tokio::net::UnixListener::from_std(socket)?
        };
        runtime.spawn(async move {
            if let Err(error) = Server::builder()
                .add_service(service)
                .serve_with_incoming(UnixListenerStream::new(listener))
                .await
            {
                tracing::error!(%error, "Motor gRPC service stopped");
            }
        });
        Ok(Self {
            incoming,
            _runtime: runtime,
        })
    }

    fn accept(
        &self,
        shutdown: &AtomicBool,
        deadline: Option<Instant>,
    ) -> anyhow::Result<Option<Accepted>> {
        while !shutdown.load(Ordering::Acquire) {
            let remaining = deadline.map_or(ACCEPT_INTERVAL, |end| {
                end.saturating_duration_since(Instant::now())
            });
            ensure!(
                !remaining.is_zero(),
                "Timed out waiting for a replacement controller"
            );
            match self.incoming.recv_timeout(ACCEPT_INTERVAL.min(remaining)) {
                Ok((assignment, mut session)) => {
                    ensure!(
                        deadline.is_none_or(|end| Instant::now() < end),
                        "Controller handoff expired"
                    );
                    session.socket.deadline = deadline;
                    return Ok(Some((assignment, session)));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("Motor gRPC service stopped")
                }
            }
        }
        Ok(None)
    }
}

fn run_owner(
    directory: &Path,
    address: &Path,
    hardware: bool,
    shutdown: &Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let listener = Listener::bind(address)?;
    let Some((assignment, mut session)) = listener.accept(shutdown, None)? else {
        return Ok(());
    };
    let installed = install_cached_assignment(
        assignment.configuration.clone(),
        &directory.join("models"),
        shutdown,
    )?;
    let arms = load_arms(&installed.arms)?;
    ensure!(
        hardware || arms.iter().all(|arm| arm.config.backend.is_none()),
        "Use motor-runtime --hardware to open hardware"
    );
    let plants = PlantOptions {
        hardware,
        socket_directory: None,
        plant_lag_seconds: DEFAULT_STAND_IN_LAG_SECONDS,
    };
    let startup = plants.prepare(&arms, true, || shutdown.load(Ordering::Acquire))?;
    let ready = match startup {
        PlantStartup::Ready(ready) => ready,
        PlantStartup::Hardware(group) => {
            let Some(ready) = wait_for_hardware(
                &group,
                session.instance,
                &mut session.socket,
                true,
                shutdown,
            )?
            else {
                return Ok(());
            };
            ready
        }
    };
    let (mut setups, links): (Vec<_>, Vec<_>) = ready.into_iter().unzip();
    let trace_root = assignment.trace_root(directory);
    for setup in &mut setups {
        setup
            .config
            .set_trace_directory(trace_root.to_string_lossy().into_owned());
    }
    let mut previous = session.instance;
    let stopping = Arc::clone(shutdown);
    tracing::info!(configuration_id = %installed.id, "Motor runtime started");
    let reports = run_supervised(
        &mut setups,
        &links,
        session,
        shutdown,
        Recovery::ReplaceController,
        move |deadline| loop {
            let (next, replacement) = listener
                .accept(&stopping, Some(deadline))?
                .context("Motor runtime is stopping")?;
            // ROBOT-SAFETY: Only the same assignment, including its activation and USB
            // bindings, can inherit these loops. A new assignment needs a fresh startup.
            if next != assignment || replacement.instance == previous {
                tracing::warn!("Rejected a different assignment or reused controller instance");
                continue;
            }
            previous = replacement.instance;
            break Ok(replacement);
        },
    )?;
    report_controller_shutdown(setups, links, &reports);
    Ok(())
}
