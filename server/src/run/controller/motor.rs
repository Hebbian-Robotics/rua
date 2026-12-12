use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use hebbian_rua_controller::controller_transport::MotorRuntimeId;
use hebbian_rua_controller_cloud::HANDSHAKE_TIMEOUT;
use hebbian_rua_server::controller_process::supervise_enrolled_controller;

use super::socket::{self, Assignment, MotorSocket};
use super::{
    PlantOptions, PlantStartup, Recovery, Session, load_arms, report_controller_shutdown,
    retry_connection, run_supervised, shutdown_flag, wait_for_hardware,
};
use crate::controller_setup::{DEFAULT_STAND_IN_LAG_SECONDS, install_cached_assignment};

const ACCEPT_INTERVAL: Duration = Duration::from_millis(20);

pub(crate) fn run_motor_runtime(
    directory: PathBuf,
    hardware: bool,
    managed_child: bool,
) -> anyhow::Result<()> {
    let shutdown = shutdown_flag()?;
    let address = socket::socket_path(&directory)?;
    if managed_child {
        return retry_connection(run_owner(&directory, &address, hardware, &shutdown), true);
    }
    let mut command =
        std::process::Command::new(hebbian_rua_controller::running_executable_for_child()?);
    command
        .args(["motor-runtime", "--managed-child", "--directory"])
        .arg(directory);
    if hardware {
        command.arg("--hardware");
    }
    supervise_enrolled_controller(&mut command, &shutdown)
}

struct Listener {
    runtime_id: MotorRuntimeId,
    socket: UnixListener,
    lock: Arc<File>,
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
        Ok(Self {
            socket,
            lock: Arc::new(lock),
            runtime_id: MotorRuntimeId(*uuid::Uuid::new_v4().as_bytes()),
        })
    }

    fn accept(
        &self,
        shutdown: &AtomicBool,
        deadline: Option<Instant>,
    ) -> anyhow::Result<Option<(Assignment, Session<MotorSocket>)>> {
        while !shutdown.load(Ordering::Acquire) {
            let remaining = deadline.map_or(HANDSHAKE_TIMEOUT, |end| {
                end.saturating_duration_since(Instant::now())
            });
            ensure!(
                !remaining.is_zero(),
                "Timed out waiting for a replacement controller"
            );
            match self.socket.accept() {
                Ok((stream, _)) => {
                    let connection = match socket::handshake(
                        stream,
                        self.runtime_id,
                        Arc::clone(&self.lock),
                        deadline,
                        remaining.min(HANDSHAKE_TIMEOUT),
                    ) {
                        Ok(connection) => connection,
                        Err(error) => {
                            tracing::warn!(%error, "Rejected controller handshake");
                            continue;
                        }
                    };
                    ensure!(
                        deadline.is_none_or(|end| Instant::now() < end),
                        "Controller handoff expired"
                    );
                    return Ok(Some(connection));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(ACCEPT_INTERVAL.min(remaining));
                }
                Err(error) => return Err(error.into()),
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
