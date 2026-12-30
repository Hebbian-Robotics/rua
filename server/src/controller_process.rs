use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::Context;

struct GuardedController {
    child: Child,
    reports: Arc<Mutex<ReportPipe>>,
}

#[derive(Default, PartialEq, Eq)]
enum ReportPipe {
    #[default]
    Reading,
    Eof,
    Failed,
}

fn read_reports(mut stderr: impl Read, reports: &Mutex<ReportPipe>) {
    let mut buffer = [0; 8192];
    let (pipe, failure) = loop {
        match stderr.read(&mut buffer) {
            Ok(0) => break (ReportPipe::Eof, None),
            Ok(count) => {
                // WHY: Keep watching for guard EOF even if the supervisor's log sink closes.
                let _ = std::io::stderr().write_all(&buffer[..count]);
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
    *reports
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = pipe;
    if let Some(failure) = failure {
        tracing::warn!("{failure}");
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
        let reports = Arc::new(Mutex::new(ReportPipe::default()));
        let received_reports = Arc::clone(&reports);
        std::thread::spawn(move || read_reports(stderr, &received_reports));
        Ok(Self { child, reports })
    }

    // WHY: A failed reader proves nothing about the inherited writer.
    // Only a gone process group permits reconnect in that case.
    pub(crate) fn guard_released(&mut self) -> bool {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            return false;
        }
        let reports = self
            .reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *reports {
            ReportPipe::Reading => false,
            ReportPipe::Eof => true,
            ReportPipe::Failed => i32::try_from(self.child.id()).is_ok_and(|id| {
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(id), None)
                    == Err(nix::errno::Errno::ESRCH)
            }),
        }
    }
}

#[derive(Clone, Copy)]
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
        if let Some(status) = process
            .child
            .try_wait()
            .context("Cannot inspect the controller process")?
        {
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
        let reports = Mutex::new(ReportPipe::default());
        read_reports(FailedReportPipe, &reports);
        let reports = reports
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(reports == ReportPipe::Failed);
    }
}
