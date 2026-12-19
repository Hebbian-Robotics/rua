use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use anyhow::{Context, ensure};
use hebbian_rua_controller::controller_transport::ControllerInstanceId;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;
use uuid::Uuid;

use crate::controller_grpc::{ControllerAssignment, ControllerIngress, ServerConnection};
use hebbian_rua_controller_cloud::wire::controller_link_server::ControllerLinkServer;

const REMEMBERED_REPORTS: usize = 128;

#[derive(Clone)]
pub enum PlantSelection {
    ConfiguredHardware,
    Simulator { socket_directory: PathBuf },
    NoPhysicsStandIn { lag_seconds: f64 },
}

pub struct ControllerLaunch {
    pub executable: PathBuf,
    pub arms: Vec<(String, PathBuf)>,
    pub plant: PlantSelection,
}

pub struct ControllerProcess {
    guarded: GuardedController,
    accepted: mpsc::Receiver<ServerConnection>,
    _runtime: tokio::runtime::Runtime,
    instance: Uuid,
    pub(crate) configuration_id: Uuid,
}

struct GuardedController {
    child: Child,
    reports: Arc<Mutex<ControllerReports>>,
}

#[derive(Default, PartialEq, Eq)]
enum ReportPipe {
    #[default]
    Reading,
    Eof,
    Failed,
}

#[derive(Default)]
struct ControllerReports {
    pipe: ReportPipe,
    lines: VecDeque<String>,
    changed: bool,
}

impl ControllerReports {
    fn record(&mut self, line: String) {
        if self.lines.len() == REMEMBERED_REPORTS {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
        self.changed = true;
    }
}

fn read_reports(stderr: impl Read, reports: &Mutex<ControllerReports>) {
    let mut reader = BufReader::new(stderr);
    let mut bytes = Vec::new();
    let (pipe, failure) = loop {
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break (ReportPipe::Eof, None),
            Ok(_) => {
                let line = String::from_utf8_lossy(&bytes);
                eprint!("{line}");
                reports
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record(line.trim_end().to_owned());
                bytes.clear();
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                break (
                    ReportPipe::Failed,
                    Some(format!("Controller report pipe failed: {error}")),
                );
            }
        }
    };
    let mut reports = reports
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reports.pipe = pipe;
    if let Some(failure) = failure {
        tracing::warn!("{failure}");
        reports.record(failure);
    }
}

impl ControllerProcess {
    pub fn start(configuration: &ControllerLaunch) -> anyhow::Result<Self> {
        ensure!(!configuration.arms.is_empty(), "A controller needs an arm");
        let instance = Uuid::new_v4();
        let credential = Uuid::new_v4().to_string();
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = {
            let _runtime_context = runtime.enter();
            tokio::net::TcpListener::from_std(listener)?
        };
        let configuration_id =
            crate::controller_bootstrap::local_configuration_id(&configuration.arms)?;
        let (ingress, accepted) = ControllerIngress::new(
            credential.clone(),
            ControllerAssignment::LocalLaunch {
                instance: ControllerInstanceId(*instance.as_bytes()),
                configuration_id,
            },
            configuration
                .arms
                .iter()
                .map(|(arm, _)| arm.clone())
                .collect(),
        );
        runtime.spawn(async move {
            if let Err(error) = Server::builder()
                .add_service(ControllerLinkServer::new(ingress))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
            {
                tracing::warn!(%error, "Controller listener stopped");
            }
        });
        let mut command = Command::new(&configuration.executable);
        command
            .arg("controller")
            .arg("--server-endpoint")
            .arg(format!("http://{address}"))
            .env("RUA_CONTROLLER_CREDENTIAL", credential)
            .arg("--server-pid")
            .arg(std::process::id().to_string())
            .arg("--instance")
            .arg(instance.to_string());
        for (arm, config) in &configuration.arms {
            command
                .arg("--arm")
                .arg(format!("{arm}={}", config.display()));
        }
        match &configuration.plant {
            PlantSelection::ConfiguredHardware => command.arg("--hardware"),
            PlantSelection::Simulator { socket_directory } => {
                command.arg("--socket-directory").arg(socket_directory)
            }
            PlantSelection::NoPhysicsStandIn { lag_seconds } => command
                .arg("--plant-lag-seconds")
                .arg(lag_seconds.to_string()),
        };
        Ok(Self {
            guarded: GuardedController::spawn(&mut command)?,
            accepted,
            _runtime: runtime,
            instance,
            configuration_id,
        })
    }

    #[must_use]
    pub fn instance(&self) -> ControllerInstanceId {
        ControllerInstanceId(*self.instance.as_bytes())
    }

    #[must_use]
    pub fn process_id(&self) -> u32 {
        self.guarded.child.id()
    }

    pub fn try_accept(&self) -> anyhow::Result<Option<ServerConnection>> {
        match self.accepted.try_recv() {
            Ok(connection) => Ok(Some(connection)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Controller listener stopped"))
            }
        }
    }

    pub fn try_wait(&mut self) -> anyhow::Result<Option<ExitStatus>> {
        self.guarded.try_wait()
    }

    pub fn stop_controller(&mut self) -> anyhow::Result<()> {
        self.guarded.stop_controller()
    }

    #[must_use]
    pub fn report_pipe_closed(&self) -> bool {
        self.guarded.report_pipe_closed()
    }

    pub(crate) fn guard_released(&mut self) -> bool {
        self.guarded.guard_released()
    }

    pub(crate) fn take_updated_reports(&self) -> Option<Vec<String>> {
        self.guarded.take_updated_reports()
    }
}

impl GuardedController {
    fn spawn(command: &mut Command) -> anyhow::Result<Self> {
        crate::child_process_group::remove_operator_credentials(command);
        let mut child = command
            .process_group(0)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("Cannot start the motor controller")?;
        let stderr = child
            .stderr
            .take()
            .context("The controller has no report pipe")?;
        let reports = Arc::new(Mutex::new(ControllerReports::default()));
        let received_reports = Arc::clone(&reports);
        std::thread::spawn(move || read_reports(stderr, &received_reports));
        Ok(Self { child, reports })
    }

    pub fn try_wait(&mut self) -> anyhow::Result<Option<ExitStatus>> {
        self.child
            .try_wait()
            .context("Cannot inspect the controller process")
    }

    // WHY: Stopping the controller does not stop its independent guard; the guard remains
    // responsible for the arm until release is verified.
    pub fn stop_controller(&mut self) -> anyhow::Result<()> {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            self.child
                .kill()
                .context("Cannot stop the motor controller")?;
        }
        Ok(())
    }

    // WHY: A closed stderr pipe confirms controller/guard process release, not motor torque.
    #[must_use]
    pub fn report_pipe_closed(&self) -> bool {
        self.reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pipe
            == ReportPipe::Eof
    }

    // WHY: A failed reader proves nothing about the inherited writer.
    // Only a gone process group permits reconnect in that case.
    pub(crate) fn guard_released(&mut self) -> bool {
        if !matches!(self.try_wait(), Ok(Some(_))) {
            return false;
        }
        let reports = self
            .reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match reports.pipe {
            ReportPipe::Reading => false,
            ReportPipe::Eof => true,
            ReportPipe::Failed => i32::try_from(self.child.id()).is_ok_and(|id| {
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(id), None)
                    == Err(nix::errno::Errno::ESRCH)
            }),
        }
    }

    #[must_use]
    pub(crate) fn take_updated_reports(&self) -> Option<Vec<String>> {
        let mut reports = self
            .reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut reports.changed).then(|| reports.lines.iter().cloned().collect())
    }
}

pub(crate) enum ControllerExit {
    Shutdown,
    Retry,
}

pub(crate) fn run_guarded_controller(
    command: &mut Command,
    shutdown: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<ControllerExit> {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    if shutdown.load(Ordering::Acquire) {
        return Ok(ControllerExit::Shutdown);
    }
    // WHY: A disconnected child exits immediately. The supervisor owns its scratch
    // directory so the guard can use the files until it finishes.
    let scratch = tempfile::tempdir()?;
    let mut process = GuardedController::spawn(command.env("TMPDIR", scratch.path()))?;
    let mut stopping = false;
    let status = loop {
        if let Some(status) = process.try_wait()? {
            break status;
        }
        if !stopping && shutdown.load(Ordering::Acquire) {
            let pid = i32::try_from(process.child.id())?;
            match nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGTERM,
            ) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                Err(error) => return Err(error.into()),
            }
            stopping = true;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    while !process.guard_released() {
        std::thread::sleep(Duration::from_millis(100));
    }
    if stopping || shutdown.load(Ordering::Acquire) {
        return Ok(ControllerExit::Shutdown);
    }
    // WHY: A clean server-initiated shutdown retires one assignment. A new
    // process can fetch the replacement after the guard has released the device.
    anyhow::ensure!(
        status.success() || status.code() == Some(ENROLLED_CONTROLLER_RETRY),
        "Controller stopped with {status}"
    );
    Ok(ControllerExit::Retry)
}

pub fn supervise_enrolled_controller(
    command: &mut Command,
    shutdown: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<()> {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    while let ControllerExit::Retry = run_guarded_controller(command, shutdown)? {
        for _ in 0..20 {
            if shutdown.load(Ordering::Acquire) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

pub const ENROLLED_CONTROLLER_RETRY: i32 = 75;

#[cfg(test)]
mod tests {
    use super::*;

    struct FailedReportPipe;

    impl Read for FailedReportPipe {
        fn read(&mut self, _destination: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("report pipe I/O error"))
        }
    }

    #[test]
    fn report_pipe_failure_is_visible_and_distinct_from_guard_eof() {
        let reports = Mutex::new(ControllerReports::default());
        read_reports(FailedReportPipe, &reports);
        let reports = reports
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(reports.pipe == ReportPipe::Failed);
        assert!(reports.changed && reports.lines[0].contains("report pipe I/O error"));
    }
}
