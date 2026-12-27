// ROBOT-SAFETY: Start the separate guard before torque goes on. If heartbeats stop it takes over the bus and supervises the hold; faults, effort, drift or the hold deadline release the control group.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, channel, sync_channel};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    sys::signal::{Signal, kill},
    unistd::Pid,
};

use crate::config::{ControllerConfig, GuardTiming};
use crate::limits::{check_effort, max_joint_deviation};
use crate::plant::{Feedback, Plant, PlantWritePermit, Reconnection};

const CONTROLLER_EXIT: Duration = Duration::from_secs(2);
const CONTROLLER_EXIT_GRACE: Duration = Duration::from_millis(100);
const BUS_TAKEOVER_GRACE: Duration = Duration::from_millis(100);
const BUS_TAKEOVER_RETRY: Duration = Duration::from_millis(10);
const SUPERVISOR_START: Duration = Duration::from_secs(10);
const DETACH_WAIT: Duration = Duration::from_secs(3);
const HEARTBEAT_READ_BUFFER_BYTES: usize = 4096;
const HEARTBEAT: u8 = b'.';
const RELEASE_CONFIRMED: u8 = b'!';

pub(crate) struct HoldSupervisor<'a> {
    config: &'a ControllerConfig,
    hold_limit: Duration,
    reference_positions: Vec<f64>,
    started_at: Instant,
}

impl<'a> HoldSupervisor<'a> {
    #[must_use]
    pub fn new(
        config: &'a ControllerConfig,
        timing: GuardTiming,
        reference_positions: Vec<f64>,
        started_at: Instant,
    ) -> Self {
        Self {
            config,
            hold_limit: timing.hold_limit,
            reference_positions,
            started_at,
        }
    }

    #[must_use]
    pub(crate) fn disable_reason(
        &self,
        feedback: &Feedback,
        torque_enabled: &[bool],
        now: Instant,
    ) -> Option<String> {
        if torque_enabled.iter().any(|enabled| !enabled) {
            return Some(format!(
                "Motor status during hold: torque {torque_enabled:?}"
            ));
        }
        if let Some(fault) = &feedback.fault {
            return Some(format!("Motor status during hold: {fault}"));
        }
        if check_effort(self.config, &feedback.efforts).is_err() {
            return Some(format!("Effort limit during hold: {:?}", feedback.efforts));
        }
        if max_joint_deviation(&feedback.positions, &self.reference_positions)
            > self.config.tracking_static_margin_radians
        {
            return Some("Control group moved during hold".to_owned());
        }
        if now.duration_since(self.started_at) > self.hold_limit {
            return Some(format!(
                "Controller silent for over {} s",
                self.hold_limit.as_secs_f64()
            ));
        }
        None
    }
}

pub trait GuardedControlGroup {
    #[must_use]
    fn bus_may_be_busy(error: &anyhow::Error) -> bool {
        error.downcast_ref::<io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy
            )
        })
    }

    fn read(&mut self) -> anyhow::Result<(Feedback, Vec<bool>)>;
    fn release(&mut self) -> anyhow::Result<()>;
}

struct GuardReading {
    feedback: Feedback,
    torque: Vec<bool>,
}

impl GuardReading {
    fn read(
        control_group: &mut impl GuardedControlGroup,
        config: &ControllerConfig,
    ) -> anyhow::Result<Self> {
        let (feedback, torque) = control_group.read()?;
        feedback
            .measured_positions(config)
            .context("Guard received malformed feedback; releasing the control group")?;
        anyhow::ensure!(
            torque.len() == config.driven_motor_count(),
            "Cannot confirm torque for every motor; the control group may still be powered"
        );
        Ok(Self { feedback, torque })
    }
}

fn release_and_confirm(
    control_group: &mut impl GuardedControlGroup,
    config: &ControllerConfig,
) -> anyhow::Result<()> {
    control_group
        .release()
        .context("The guard could not release the control group; it may still be powered")?;
    let (_, torque) = control_group.read().context(
        "Could not confirm motor torque after release; the control group may still be powered",
    )?;
    anyhow::ensure!(
        torque.len() == config.driven_motor_count() && torque.iter().all(|enabled| !enabled),
        "Could not confirm that all motors released; the control group may still be powered: {torque:?}"
    );
    Ok(())
}

struct GuardReports {
    sender: Option<SyncSender<serde_json::Value>>,
    drained: Receiver<()>,
}

impl GuardReports {
    fn start() -> Self {
        let (reports, receiver) = sync_channel(8);
        let (done, drained) = channel();
        // ROBOT-SAFETY: A stalled stderr consumer cannot delay a bus takeover or release.
        let worker = std::thread::Builder::new()
            .name("motor-guard-reports".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    let _ = writeln!(io::stderr().lock(), "{event}");
                }
                let _ = done.send(());
            });
        Self {
            sender: worker.ok().map(|_| reports),
            drained,
        }
    }

    fn report(&self, message: &str) {
        self.send(serde_json::json!({ "guard": message }));
    }

    fn send(&self, event: serde_json::Value) {
        if let Some(reports) = &self.sender {
            let _ = reports.try_send(event);
        }
    }

    fn finish(self) {
        // WHY: Give the final outcome a chance to reach stderr after releasing the bus.
        drop(self.sender);
        let _ = self.drained.recv_timeout(Duration::from_millis(50));
    }
}

// WHY: The guard is reparented when its controller exits, so the parent ID detects that loss.
fn controller_alive(controller_pid: u32) -> bool {
    std::os::unix::process::parent_id() == controller_pid
}

fn kill_controller(controller_pid: u32) -> anyhow::Result<()> {
    if !controller_alive(controller_pid) {
        return Ok(());
    }
    let process_id =
        i32::try_from(controller_pid).context("The controller's process id is out of range")?;
    match kill(Pid::from_raw(process_id), Signal::SIGKILL) {
        // CONSTRAINT: The controller may have exited since the parent check.
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(error) => return Err(error).context("Cannot kill the controller"),
    }
    let deadline = Instant::now() + CONTROLLER_EXIT;
    while controller_alive(controller_pid) {
        if Instant::now() > deadline {
            bail!("Controller did not exit after SIGKILL");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn take_over_after_controller_loss<A: GuardedControlGroup>(
    controller_pid: u32,
    pipe_closed: bool,
    reports: &GuardReports,
    open_control_group: &mut impl FnMut() -> anyhow::Result<A>,
) -> anyhow::Result<A> {
    if pipe_closed {
        // ROBOT-SAFETY: Process exit can close the pipe before the guard is
        // reparented. Give exit time to finish before treating the controller as stalled.
        let exit_grace = Instant::now() + CONTROLLER_EXIT_GRACE;
        while controller_alive(controller_pid) && Instant::now() < exit_grace {
            std::thread::sleep(BUS_TAKEOVER_RETRY);
        }
    }
    if controller_alive(controller_pid) {
        reports.report(&format!(
            "Controller (pid {controller_pid}) stalled; stopping it to take over the bus"
        ));
        kill_controller(controller_pid)
            .context("Could not stop the stalled controller; the control group is unsupervised")?;
    } else {
        reports.report(&format!(
            "Controller (pid {controller_pid}) is gone; taking over the bus"
        ));
    }
    take_over_bus(open_control_group).context(
        "Could not open the bus to take over; the control group may still be powered and is unsupervised",
    )
}

fn take_over_bus<A: GuardedControlGroup>(
    open_control_group: &mut impl FnMut() -> anyhow::Result<A>,
) -> anyhow::Result<A> {
    // CONSTRAINT: Reparenting confirms process exit, but the OS can still be closing the
    // exclusive descriptor. Keep taking the exclusive path and retry only briefly.
    let deadline = Instant::now() + BUS_TAKEOVER_GRACE;
    loop {
        match open_control_group() {
            Err(error) if A::bus_may_be_busy(&error) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(remaining.min(BUS_TAKEOVER_RETRY));
            }
            outcome => return outcome,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum GuardOutcome {
    ControllerDetached,
    TookOverMotorsAlreadyOff,
    HeldThenReleased { reason: String },
}

impl std::fmt::Display for GuardOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ControllerDetached => formatter.write_str(
                "Controller released the control group and detached; the guard never took over",
            ),
            Self::TookOverMotorsAlreadyOff => formatter.write_str(
                "Guard took over the bus, found the motors already off and released them",
            ),
            Self::HeldThenReleased { reason } => {
                write!(
                    formatter,
                    "Guard held the control group, then released it: {reason}"
                )
            }
        }
    }
}

// WHY: Read the heartbeat pipe on its own thread, so the guard can time its silence.
fn listen_for_heartbeats(mut heartbeats: impl Read + Send + 'static) -> Receiver<GuardMessage> {
    let (beats, listener) = channel();
    std::thread::spawn(move || {
        let mut buffer = [0_u8; HEARTBEAT_READ_BUFFER_BYTES];
        loop {
            let message = match heartbeats.read(&mut buffer) {
                Ok(count) => match buffer[..count].split_last() {
                    Some((&RELEASE_CONFIRMED, preceding))
                        if preceding.iter().all(|byte| *byte == HEARTBEAT) =>
                    {
                        GuardMessage::ReleaseConfirmed
                    }
                    Some((&HEARTBEAT, preceding))
                        if preceding.iter().all(|byte| *byte == HEARTBEAT) =>
                    {
                        GuardMessage::Heartbeat
                    }
                    _ => GuardMessage::Closed,
                },
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => GuardMessage::Closed,
            };
            let terminal = !matches!(message, GuardMessage::Heartbeat);
            if beats.send(message).is_err() || terminal {
                return;
            }
        }
    });
    listener
}

enum GuardMessage {
    Heartbeat,
    ReleaseConfirmed,
    Closed,
}

// ROBOT-SAFETY: Open the exclusive bus only after controller heartbeats stop. Failure to take over or release may leave the control group powered and must be reported.
pub fn guard<A: GuardedControlGroup>(
    config: &ControllerConfig,
    controller_pid: u32,
    heartbeats: impl Read + Send + 'static,
    mut open_control_group: impl FnMut() -> anyhow::Result<A>,
) -> anyhow::Result<GuardOutcome> {
    let timing = config
        .guard_timing
        .context("The config has no guard section")?;
    println!("ready");
    std::io::stdout().flush()?;
    let listener = listen_for_heartbeats(heartbeats);
    let reports = GuardReports::start();

    let mut control_group: Option<A> = None;
    let mut controller_attached = true;
    let mut hold: Option<HoldSupervisor> = None;
    let result = (|| -> anyhow::Result<GuardOutcome> {
        loop {
            let wait = if hold.is_some() || !controller_attached {
                timing.poll
            } else {
                timing.heartbeat_timeout
            };
            let heard = if controller_attached {
                listener.recv_timeout(wait)
            } else {
                std::thread::sleep(wait);
                Err(RecvTimeoutError::Timeout)
            };
            match heard {
                Ok(GuardMessage::Heartbeat) => {
                    if hold.is_some() {
                        reports.report("Controller heartbeat resumed");
                    }
                    hold = None;
                    continue;
                }
                Ok(GuardMessage::ReleaseConfirmed) if control_group.is_none() => {
                    return Ok(GuardOutcome::ControllerDetached);
                }
                Ok(GuardMessage::Closed | GuardMessage::ReleaseConfirmed)
                | Err(RecvTimeoutError::Disconnected) => controller_attached = false,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if control_group.is_none() {
                control_group = Some(take_over_after_controller_loss(
                    controller_pid,
                    !controller_attached,
                    &reports,
                    &mut open_control_group,
                )?);
                reports.send(serde_json::json!({
                    "event": "motor_guard_takeover",
                    "guard": "Guard took over the motor bus"
                }));
            }
            let GuardReading { feedback, torque } = GuardReading::read(
                control_group.as_mut().context(
                    "Guard lost its control group handle; the control group may still be powered and is unsupervised",
                )?,
                config,
            )?;
            if torque.iter().all(|enabled| !enabled) {
                if !controller_attached {
                    return Ok(GuardOutcome::TookOverMotorsAlreadyOff);
                }
                hold = None;
                continue;
            }
            let now = Instant::now();
            if hold.is_none() {
                hold = Some(HoldSupervisor::new(
                    config,
                    timing,
                    feedback.positions.clone(),
                    now,
                ));
                reports.report(if controller_attached {
                    "Controller heartbeat lost; supervising hold"
                } else {
                    "Controller exited with motors enabled; supervising hold"
                });
            }
            if let Some(reason) = hold
                .as_ref()
                .and_then(|hold| hold.disable_reason(&feedback, &torque, now))
            {
                reports.report(&format!("{reason}; disabling"));
                return Ok(GuardOutcome::HeldThenReleased { reason });
            }
        }
    })();
    let release = control_group.take().map_or(Ok(()), |mut control_group| {
        release_and_confirm(&mut control_group, config)
            .inspect_err(|error| {
                reports.report(&format!(
                    "Release failed; the control group may still be powered: {error:#}"
                ));
            })
            .inspect(|()| reports.report("Control group released"))
    });
    reports.finish();
    release?;
    result
}

fn make_heartbeat_nonblocking(pipe: &impl AsFd) -> std::io::Result<()> {
    let flags = OFlag::from_bits_retain(fcntl(pipe, FcntlArg::F_GETFL)?);
    fcntl(pipe, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}

fn write_heartbeat(pipe: &mut impl Write) -> anyhow::Result<()> {
    // INVARIANT: A full pipe means the guard stopped consuming heartbeats. Report that
    // failure immediately rather than blocking the motor loop behind it.
    pipe.write_all(&[HEARTBEAT])
        .context("The safety guard heartbeat could not be delivered")
}

enum GuardAttachment {
    Starting,
    Attached(ChildStdin),
    Detached,
}

pub(crate) struct GuardProcess {
    child: Child,
    attachment: GuardAttachment,
}

impl GuardProcess {
    fn spawn(config_path: &Path) -> anyhow::Result<Self> {
        let child = Command::new(crate::running_executable_for_child()?)
            .arg("guard")
            .arg("--config")
            .arg(config_path)
            .arg("--controller-pid")
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("Cannot start the guard")?;
        Ok(Self {
            child,
            attachment: GuardAttachment::Starting,
        })
    }

    fn attach(&mut self, keepalive: &mut dyn FnMut() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let pipe = self
            .child
            .stdin
            .as_mut()
            .context("The guard has no heartbeat pipe")?;
        make_heartbeat_nonblocking(pipe)?;
        let stdout = self
            .child
            .stdout
            .take()
            .context("The guard has no stdout")?;
        let (ready, hearing) = channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let result =
                std::io::BufRead::read_line(&mut std::io::BufReader::new(stdout), &mut line);
            let _ = ready.send(result.map(|_| line));
        });
        let deadline = Instant::now() + SUPERVISOR_START;
        loop {
            keepalive()?;
            match hearing.recv_timeout(
                Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
            ) {
                Ok(Ok(line)) if line.trim() == "ready" => break,
                Ok(Ok(_)) => bail!("The safety guard did not report readiness; check the logs"),
                Ok(Err(error)) => {
                    return Err(error).context("Cannot read the safety guard readiness report");
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(RecvTimeoutError::Timeout) => {
                    bail!("The safety guard did not start within 10 seconds; try enabling again")
                }
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("The safety guard readiness reader stopped")
                }
            }
        }
        self.check_child()?;
        let pipe = self
            .child
            .stdin
            .as_mut()
            .context("The guard has no heartbeat pipe")?;
        write_heartbeat(pipe)?;
        let pipe = self
            .child
            .stdin
            .take()
            .context("The guard has no heartbeat pipe")?;
        self.attachment = GuardAttachment::Attached(pipe);
        tracing::debug!(pid = self.child.id(), "Safety guard ready");
        Ok(())
    }

    fn check_child(&mut self) -> anyhow::Result<()> {
        if let Some(status) = self
            .child
            .try_wait()
            .context("Cannot check whether the safety guard is alive")?
        {
            bail!("The safety guard exited with {status}");
        }
        Ok(())
    }

    pub(crate) fn heartbeat(&mut self) -> anyhow::Result<()> {
        self.check_child()?;
        let GuardAttachment::Attached(pipe) = &mut self.attachment else {
            bail!("The safety guard is not attached");
        };
        write_heartbeat(pipe)
    }

    #[must_use]
    fn detach(&mut self) -> (bool, Vec<String>) {
        let mut cleanup_errors = Vec::new();
        let previous = std::mem::replace(&mut self.attachment, GuardAttachment::Detached);
        let pipe = match previous {
            GuardAttachment::Attached(pipe) => Some(pipe),
            GuardAttachment::Starting => self.child.stdin.take(),
            GuardAttachment::Detached => None,
        };
        if let Some(mut pipe) = pipe
            && let Err(error) = pipe.write_all(&[RELEASE_CONFIRMED])
        {
            cleanup_errors.push(format!(
                "Could not deliver the guard release confirmation: {error}"
            ));
        }
        let mut deadline = Instant::now() + DETACH_WAIT;
        let mut killed = false;
        let reaped = loop {
            match self.child.try_wait() {
                Ok(Some(status)) if status.success() => break true,
                Ok(Some(status)) => {
                    cleanup_errors.push(format!("The safety guard exited with {status}"));
                    break true;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) if killed => break false,
                Ok(None) => {
                    cleanup_errors.push("The safety guard did not exit".to_owned());
                    if let Err(error) = self.child.kill() {
                        cleanup_errors
                            .push(format!("Could not terminate the safety guard: {error}"));
                        break matches!(self.child.try_wait(), Ok(Some(_)));
                    }
                    killed = true;
                    deadline = Instant::now() + DETACH_WAIT;
                }
                Err(error) => {
                    cleanup_errors.push(format!("The safety guard: {error}"));
                    break false;
                }
            }
        };
        (reaped, cleanup_errors)
    }
}

// ROBOT-SAFETY: A plant with a guard process behind it: the guard starts before torque goes
// on, hears every cycle, and is let go once the motors are off.
pub struct GuardedPlant<P: Plant> {
    inner: P,
    config_path: tempfile::TempPath,
    guard: Option<GuardProcess>,
}

impl<P: Plant> GuardedPlant<P> {
    pub fn new(inner: P, config: &ControllerConfig) -> anyhow::Result<Self> {
        // ROBOT-SAFETY: The guard must inherit the settings used to open this bus, even if
        // the original config or a deferred device reference changes before enable.
        let mut snapshot = tempfile::NamedTempFile::new()?;
        serde_json::to_writer(&mut snapshot, config)?;
        Ok(Self {
            inner,
            config_path: snapshot.into_temp_path(),
            guard: None,
        })
    }

    #[must_use]
    pub fn inner(&self) -> &P {
        &self.inner
    }
    fn attach_spawned_guard(
        &mut self,
        guard: GuardProcess,
        keepalive: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        // ROBOT-SAFETY: Keep ownership on readiness or first-heartbeat failure. The enable
        // failure path releases torque before detaching any guard that may be live.
        self.guard.insert(guard).attach(keepalive)
    }
    fn detach_guard_after_release(&mut self, released: anyhow::Result<()>) -> anyhow::Result<()> {
        // INVARIANT: A guard is let go only once the motors are off; after a failed
        // release it is kept, and with the heartbeats stopped it takes over
        // and supervises the hold.
        released?;
        let cleanup_errors = self.stop_guard();
        if let Some(error) = cleanup_errors.into_iter().next() {
            bail!(error);
        }
        Ok(())
    }
}

impl<P: Plant> Plant for GuardedPlant<P> {
    fn effort_unit(&self) -> Option<hebbian_contracts::EffortUnit> {
        self.inner.effort_unit()
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        self.inner.read_feedback_into(feedback)
    }

    fn command(
        &mut self,
        permit: &PlantWritePermit,
        positions: &[f64],
        seconds: f64,
    ) -> anyhow::Result<()> {
        self.inner.command(permit, positions, seconds)
    }

    fn command_gripper(&mut self, permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()> {
        self.inner.command_gripper(permit, angle)
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        self.inner.preflight()
    }

    fn enable(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.inner.enable(permit)
    }

    fn reconnect(&mut self) -> Reconnection {
        self.inner.reconnect()
    }

    fn inspect_startup(&mut self) -> anyhow::Result<crate::plant::RecoveryObservation> {
        self.inner.inspect_startup()
    }

    fn observe_recovery(&mut self) -> anyhow::Result<crate::plant::RecoveryObservation> {
        self.inner.observe_recovery()
    }

    fn hold_recovery(
        &mut self,
        permit: &PlantWritePermit,
    ) -> anyhow::Result<crate::plant::RecoveryObservation> {
        self.inner.hold_recovery(permit)
    }

    fn enable_recovery(
        &mut self,
        permit: &PlantWritePermit,
        drift_limit_radians: f64,
    ) -> anyhow::Result<crate::plant::RecoveryObservation> {
        self.inner.enable_recovery(permit, drift_limit_radians)
    }

    fn release(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        let released = self.inner.release(permit);
        self.detach_guard_after_release(released)
    }

    fn start_guard(&mut self) -> anyhow::Result<()> {
        self.start_guard_with_keepalive(&mut || Ok(()))
    }

    fn start_guard_with_keepalive(
        &mut self,
        keepalive: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if let Some(previous) = &mut self.guard {
            if matches!(previous.attachment, GuardAttachment::Attached(_)) {
                return previous.heartbeat();
            }
            anyhow::ensure!(
                previous.child.try_wait()?.is_some(),
                "The previous safety guard has not exited",
            );
            self.guard = None;
        }
        self.attach_spawned_guard(GuardProcess::spawn(&self.config_path)?, keepalive)
    }

    fn heartbeat(&mut self) -> anyhow::Result<()> {
        match &mut self.guard {
            Some(guard) => guard.heartbeat(),
            None => Ok(()),
        }
    }

    fn stop_guard(&mut self) -> Vec<String> {
        let Some(guard) = &mut self.guard else {
            return Vec::new();
        };
        let (reaped, errors) = guard.detach();
        if reaped {
            self.guard = None;
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn a_guard_that_stops_reading_cannot_block_the_heartbeat() {
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        make_heartbeat_nonblocking(&writer).unwrap();
        write_heartbeat(&mut writer).unwrap();
        let mut byte = [0];
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b".");
        let filling = [b'.'; 4096];
        let mut filled = 0;
        loop {
            match writer.write(&filling) {
                Ok(0) => panic!("pipe write made no progress"),
                Ok(count) => filled += count,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        let failure = write_heartbeat(&mut writer).unwrap_err();
        assert_eq!(
            failure.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        // CONSTRAINT: A macOS pipe may fill in less than one chunk. Drain what was
        // written so the next heartbeat also fits on systems that free whole pages.
        reader.read_exact(&mut vec![0; filled]).unwrap();
        write_heartbeat(&mut writer).unwrap();
    }

    #[test]
    fn an_exited_guard_is_detected_even_if_its_heartbeat_pipe_stays_open() {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut child = Command::new("true")
            .stdin(Stdio::from(reader.try_clone().unwrap()))
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        let heartbeat_descriptor: std::os::fd::OwnedFd = writer.into();
        let mut guard = GuardProcess {
            child,
            attachment: GuardAttachment::Attached(ChildStdin::from(heartbeat_descriptor)),
        };
        let failure = guard.heartbeat().unwrap_err();
        assert!(failure.to_string().contains("safety guard exited"));
        drop(reader);
    }

    use crate::config::{GuardConfig, TEST_CONFIG};

    fn config() -> ControllerConfig {
        let mut config = ControllerConfig::parse(TEST_CONFIG).unwrap().into_input();
        config.guard = Some(GuardConfig {
            heartbeat_timeout_seconds: 0.05,
            poll_seconds: 0.01,
            hold_limit_seconds: 5.0,
        });
        ControllerConfig::try_from(config).unwrap()
    }

    fn feedback(positions: &[f64]) -> Feedback {
        Feedback {
            positions: positions.to_vec(),
            velocities: vec![0.0; positions.len()],
            efforts: vec![0.0; positions.len()],
            ..Feedback::default()
        }
    }

    #[test]
    fn a_hold_ends_on_a_fault_an_effort_spike_drift_lost_torque_or_the_time_limit() {
        let config = config();
        let timing = config.guard_timing.unwrap();
        let start = Instant::now();
        let n = config.joint_count;
        let rest = vec![0.0; n];
        let supervisor = HoldSupervisor::new(&config, timing, rest.clone(), start);
        let enabled = vec![true; n];
        assert_eq!(
            supervisor.disable_reason(&feedback(&rest), &enabled, start),
            None
        );

        let mut faulty = feedback(&rest);
        faulty.fault = Some("1: ok 80C".into());
        assert!(
            supervisor
                .disable_reason(&faulty, &enabled, start)
                .unwrap()
                .contains("80C")
        );

        let mut straining = feedback(&rest);
        straining.efforts[0] = config.joint_effort_limits[0] * 2.0;
        assert!(
            supervisor
                .disable_reason(&straining, &enabled, start)
                .unwrap()
                .contains("Effort")
        );

        let mut drifted = rest.clone();
        drifted[0] = config.tracking_static_margin_radians * 2.0;
        assert_eq!(
            supervisor.disable_reason(&feedback(&drifted), &enabled, start),
            Some("Control group moved during hold".into())
        );

        let mut lost = enabled.clone();
        lost[1] = false;
        assert!(
            supervisor
                .disable_reason(&feedback(&rest), &lost, start)
                .unwrap()
                .contains("torque")
        );

        let later = start + Duration::from_secs(6);
        assert!(
            supervisor
                .disable_reason(&feedback(&rest), &enabled, later)
                .unwrap()
                .contains("silent")
        );
    }

    struct ScriptedControlGroup {
        readings: Vec<(Feedback, Vec<bool>)>,
        released: Arc<Mutex<bool>>,
    }

    impl GuardedControlGroup for ScriptedControlGroup {
        fn read(&mut self) -> anyhow::Result<(Feedback, Vec<bool>)> {
            let mut next = self.readings.remove(0);
            if self.readings.is_empty() {
                self.readings.push(next.clone());
            }
            if *self.released.lock().unwrap() {
                next.1.fill(false);
            }
            Ok(next)
        }

        fn release(&mut self) -> anyhow::Result<()> {
            *self.released.lock().unwrap() = true;
            Ok(())
        }
    }

    struct StuckPlant {
        release_works: bool,
    }

    impl StuckPlant {
        fn try_release(&self) -> anyhow::Result<()> {
            anyhow::ensure!(self.release_works, "bus down");
            Ok(())
        }
    }

    impl Plant for StuckPlant {
        fn read_feedback_into(&mut self, reading: &mut Feedback) -> anyhow::Result<()> {
            *reading = feedback(&[0.0]);
            Ok(())
        }
        fn command(
            &mut self,
            _permit: &PlantWritePermit,
            _positions: &[f64],
            _seconds: f64,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        fn command_gripper(
            &mut self,
            _permit: &PlantWritePermit,
            _angle: f64,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        fn preflight(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn enable(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
            Ok(())
        }
        fn release(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
            self.try_release()
        }
    }

    fn release_stand_in(plant: &mut GuardedPlant<StuckPlant>) -> anyhow::Result<()> {
        let released = plant.inner.try_release();
        plant.detach_guard_after_release(released)
    }

    fn plant_with_a_stand_in_guard(release_works: bool) -> GuardedPlant<StuckPlant> {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let heartbeats = child.stdin.take();
        if let Some(pipe) = &heartbeats {
            make_heartbeat_nonblocking(pipe).unwrap();
        }
        let mut plant = GuardedPlant::new(StuckPlant { release_works }, &config()).unwrap();
        plant.guard = Some(GuardProcess {
            child,
            attachment: GuardAttachment::Attached(heartbeats.unwrap()),
        });
        plant
    }

    #[test]
    fn a_guard_that_fails_startup_is_retained_until_torque_release() {
        let child = Command::new("sh")
            .args(["-c", "echo 'not ready'; exec cat >/dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let guard = GuardProcess {
            child,
            attachment: GuardAttachment::Starting,
        };
        let mut plant = GuardedPlant::new(
            StuckPlant {
                release_works: false,
            },
            &config(),
        )
        .unwrap();
        assert!(plant.attach_spawned_guard(guard, &mut || Ok(())).is_err());
        assert!(
            plant.start_guard().is_err(),
            "a failed attachment cannot authorize enable"
        );
        assert!(release_stand_in(&mut plant).is_err());
        assert!(
            plant.guard.is_some(),
            "the guard still owns a possible takeover"
        );
        plant.inner.release_works = true;
        release_stand_in(&mut plant).unwrap();
        assert!(
            plant.guard.is_none(),
            "the failed guard is detached and reaped"
        );
    }

    #[test]
    fn a_failed_release_keeps_the_guard_and_a_successful_one_lets_it_go() {
        let mut stuck = plant_with_a_stand_in_guard(false);
        assert!(release_stand_in(&mut stuck).is_err());
        assert!(
            stuck.guard.is_some(),
            "the guard stays to supervise the hold"
        );
        if let Some(mut guard) = stuck.guard.take() {
            guard.child.kill().unwrap();
            let _ = guard.child.wait().unwrap();
        }
        let mut working = plant_with_a_stand_in_guard(true);
        release_stand_in(&mut working).unwrap();
        assert!(working.guard.is_none());
    }

    #[test]
    fn an_explicit_release_confirmation_lets_the_guard_stand_down() {
        let outcome = guard::<ScriptedControlGroup>(&config(), u32::MAX, &b".!"[..], || {
            Err(anyhow::anyhow!(
                "the guard should not take over after a confirmed release"
            ))
        })
        .unwrap();
        assert_eq!(outcome, GuardOutcome::ControllerDetached);
    }

    #[test]
    fn a_dead_controller_with_motors_on_leaves_the_arm_held_until_it_drifts_then_releases_it() {
        let config = config();
        let n = config.joint_count;
        let mut drifted = vec![0.0; n];
        drifted[0] = config.tracking_static_margin_radians * 2.0;
        let released = Arc::new(Mutex::new(false));
        let control_group = Arc::new(Mutex::new(Some(ScriptedControlGroup {
            readings: vec![
                (feedback(&vec![0.0; n]), vec![true; n]),
                (feedback(&vec![0.0; n]), vec![true; n]),
                (feedback(&drifted), vec![true; n]),
            ],
            released: Arc::clone(&released),
        })));
        // CONSTRAINT: The heartbeat pipe is already closed, and the controller (the real parent
        // of this test process is not it) counts as gone.
        let silent: &[u8] = &[];
        let outcome = guard(&config, u32::MAX, silent, || {
            Ok(control_group.lock().unwrap().take().expect("opened once"))
        })
        .unwrap();
        assert!(
            *released.lock().unwrap(),
            "the guard released the control group"
        );
        assert_eq!(
            outcome,
            GuardOutcome::HeldThenReleased {
                reason: "Control group moved during hold".into()
            }
        );
    }

    #[test]
    fn an_arm_already_without_torque_when_the_controller_goes_silent_is_released_not_held() {
        let config = config();
        let n = config.joint_count;
        let released = Arc::new(Mutex::new(false));
        let control_group = Arc::new(Mutex::new(Some(ScriptedControlGroup {
            readings: vec![(feedback(&vec![0.0; n]), vec![false; n])],
            released: Arc::clone(&released),
        })));
        let silent: &[u8] = &[];
        let outcome = guard(&config, u32::MAX, silent, || {
            Ok(control_group.lock().unwrap().take().expect("opened once"))
        })
        .unwrap();
        assert!(*released.lock().unwrap());
        assert_eq!(outcome, GuardOutcome::TookOverMotorsAlreadyOff);
    }

    struct UnreleasableControlGroup;

    impl GuardedControlGroup for UnreleasableControlGroup {
        fn read(&mut self) -> anyhow::Result<(Feedback, Vec<bool>)> {
            Ok((feedback(&[0.0, 0.0]), vec![false, false]))
        }
        fn release(&mut self) -> anyhow::Result<()> {
            bail!("bus down")
        }
    }

    #[test]
    fn a_release_that_fails_is_an_error_that_says_the_arm_may_still_be_powered() {
        let config = config();
        let silent: &[u8] = &[];
        let error = guard(&config, u32::MAX, silent, || Ok(UnreleasableControlGroup)).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("may still be powered"), "{message}");
        assert!(message.contains("bus down"), "{message}");
    }

    #[test]
    fn missing_torque_feedback_cannot_confirm_the_arm_was_released() {
        let config = config();
        for (takeover, after_release) in [
            (vec![], vec![]),
            (vec![false], vec![false, false]),
            (vec![false, false], vec![false]),
        ] {
            let released = Arc::new(Mutex::new(false));
            let mut control_group = Some(ScriptedControlGroup {
                readings: vec![
                    (feedback(&[0.0, 0.0]), takeover),
                    (feedback(&[0.0, 0.0]), after_release),
                ],
                released: Arc::clone(&released),
            });
            let error = guard(&config, u32::MAX, &[][..], || {
                Ok(control_group.take().expect("opened once"))
            })
            .unwrap_err();
            assert!(*released.lock().unwrap());
            assert!(format!("{error:#}").contains("may still be powered"));
        }
    }

    #[test]
    fn a_release_command_that_leaves_torque_on_is_not_reported_as_success() {
        struct TorqueRemainsEnabled;

        impl GuardedControlGroup for TorqueRemainsEnabled {
            fn read(&mut self) -> anyhow::Result<(Feedback, Vec<bool>)> {
                Ok((feedback(&[0.0, 0.0]), vec![false, true]))
            }

            fn release(&mut self) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let error = release_and_confirm(&mut TorqueRemainsEnabled, &config()).unwrap_err();
        assert!(format!("{error:#}").contains("may still be powered"));
    }

    #[test]
    fn a_bus_that_cannot_be_opened_during_takeover_is_an_error_naming_the_unsupervised_control_group()
     {
        let config = config();
        let silent: &[u8] = &[];
        let error =
            guard::<UnreleasableControlGroup>(&config, u32::MAX, silent, || bail!("port busy"))
                .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("unsupervised"), "{message}");
        assert!(message.contains("port busy"), "{message}");
    }

    #[test]
    fn malformed_guard_feedback_releases_instead_of_establishing_a_hold() {
        for positions in [vec![f64::NAN, 0.0], vec![0.0]] {
            let config = config();
            let released = Arc::new(Mutex::new(false));
            let mut control_group = Some(ScriptedControlGroup {
                readings: vec![(feedback(&positions), vec![true; config.joint_count])],
                released: Arc::clone(&released),
            });
            let error = guard(&config, u32::MAX, &[] as &[u8], || {
                control_group
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("Control group already opened"))
            })
            .unwrap_err();
            assert!(format!("{error:#}").contains("malformed feedback"));
            assert!(*released.lock().unwrap());
        }
    }
}
