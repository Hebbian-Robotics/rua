mod activity;
mod cycle;
mod diagnostics;
mod group;
mod inter_group;
mod recovery;
mod request_admission;
mod runner;
mod tool_pose;

#[cfg(test)]
#[cfg(feature = "host")]
mod tests;

use diagnostics::FeedbackState;
use group::{ActiveGroup, confirm_group_writes, form_groups, settle_groups, step_groups};
use inter_group::InterGroupGuard;
pub use runner::PlantWritePermit;
use runner::{Begun, Flow, PendingCycle, PreparedCycle, Runner, runner_for};

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use hdrhistogram::Histogram;

use crate::config::ControllerConfig;
use crate::control_group::{ControlGroupCore, Now};
use crate::control_group_requests::{ControlGroupRequest, SingleControlGroupRequest};
use crate::controller_endpoint::ControllerEndpoint;
use crate::cycle::CycleTimer;
use crate::plant::{Pacing, Plant};
use crate::trace::TraceSummary;
use hebbian_contracts::Command;
#[cfg(test)]
#[cfg(feature = "host")]
pub(crate) use request_admission::apply_single_request;
use request_admission::{GroupClearanceWorker, apply_control_group_request};

// CONSTRAINT: Cycle times are recorded in microseconds up to a minute, to three
// significant digits: a fixed few kilobytes however long the loop runs.
pub(super) const LONGEST_RECORDED_CYCLE_MICROSECONDS: u64 = 60_000_000;
const CYCLE_TIME_SIGNIFICANT_DIGITS: u8 = 3;
// CONSTRAINT: Bound per-group admissions per cycle so a request flood cannot stretch the control deadline.
const MAXIMUM_REQUESTS_PER_CYCLE: usize = 64;
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Report {
    pub cycle_microseconds: Histogram<u64>,
    pub trip: Option<String>,
    pub overruns: u64,
    pub trace: Option<TraceSummary>,
}

impl Report {
    #[expect(
        clippy::expect_used,
        reason = "Histogram bounds and precision are fixed valid constants."
    )]
    fn empty() -> Self {
        Self {
            cycle_microseconds: Histogram::new_with_bounds(
                1,
                LONGEST_RECORDED_CYCLE_MICROSECONDS,
                CYCLE_TIME_SIGNIFICANT_DIGITS,
            )
            .expect("the histogram bounds are valid"),
            trip: None,
            overruns: 0,
            trace: None,
        }
    }
}

#[cfg(all(feature = "host", target_os = "linux"))]
fn host_load_averages() -> Option<[f64; 3]> {
    let (one, five, fifteen) = nix::sys::sysinfo::sysinfo().ok()?.load_average();
    Some([one, five, fifteen])
}

#[cfg(all(feature = "host", not(target_os = "linux")))]
fn host_load_averages() -> Option<[f64; 3]> {
    let mut averages = [0.0_f64; 3];
    #[expect(
        unsafe_code,
        reason = "Keep native load averages on hosts without Linux sysinfo"
    )]
    // SAFETY: getloadavg writes at most 3 doubles into the buffer it is given.
    let written = unsafe { libc::getloadavg(averages.as_mut_ptr(), 3) };
    (written == 3).then_some(averages)
}

#[cfg(not(feature = "host"))]
fn host_load_averages() -> Option<[f64; 3]> {
    None
}

fn deadline_missed_message(cycle: Duration, load: Option<[f64; 3]>) -> String {
    match load {
        Some([one, five, fifteen]) => format!(
            "Loop deadline missed: {cycle:?} (host load averages 1/5/15 min: {one:.2} {five:.2} {fifteen:.2})"
        ),
        None => format!("Loop deadline missed: {cycle:?}"),
    }
}

#[expect(
    clippy::expect_used,
    reason = "run_runners returns one report per runner; this call supplies exactly one runner."
)]
pub fn run(
    plant: &mut impl Plant,
    endpoint: &mut Option<ControllerEndpoint>,
    config: &ControllerConfig,
    run_for: Option<Duration>,
    shutdown_requested: &AtomicBool,
) -> Report {
    match runner_for(
        "arm",
        plant,
        endpoint,
        config,
        Some(Path::new(&config.trace_directory)),
        TrajectoryTracking::default(),
    ) {
        Ok(runner) => run_runners(vec![runner], run_for, shutdown_requested, None)
            .pop()
            .expect("one control group, one report"),
        Err(report) => *report,
    }
}

// ROBOT-SAFETY: Run one connected control group with no local trace spool. A lost connection ends the
// loop without commanding a return to rest.
pub(crate) fn run_connected_control_group(
    control_group: &mut ControlGroupSetup<impl Plant>,
    shutdown_requested: &AtomicBool,
    disconnected: &AtomicBool,
) -> Report {
    match runner_for(
        &control_group.name,
        &mut control_group.plant,
        &mut control_group.endpoint,
        &control_group.config,
        None,
        control_group.trajectory_tracking,
    ) {
        Ok(runner) => run_runners(vec![runner], None, shutdown_requested, Some(disconnected))
            .pop()
            .unwrap_or_else(Report::empty),
        Err(report) => *report,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrajectoryTracking {
    #[default]
    Unadjusted,
    SlowOnLag,
}

pub struct ControlGroupSetup<P: Plant> {
    pub name: String,
    pub config: ControllerConfig,
    plant: P,
    trajectory_tracking: TrajectoryTracking,
    endpoint: Option<ControllerEndpoint>,
    powered_at_start: bool,
}

impl<P: Plant> ControlGroupSetup<P> {
    pub fn new(
        name: String,
        config: ControllerConfig,
        plant: P,
        endpoint: ControllerEndpoint,
    ) -> Self {
        Self {
            name,
            config,
            plant,
            trajectory_tracking: TrajectoryTracking::default(),
            endpoint: Some(endpoint),
            powered_at_start: false,
        }
    }

    #[must_use]
    pub fn with_trajectory_tracking(mut self, tracking: TrajectoryTracking) -> Self {
        self.trajectory_tracking = tracking;
        self
    }

    pub fn plant(&self) -> &P {
        &self.plant
    }

    pub fn inspect_startup(&mut self, verify_torque: bool) -> anyhow::Result<()> {
        let feedback = if verify_torque {
            let observation = self
                .plant
                .inspect_startup()
                .with_context(|| format!("{}: cannot confirm torque", self.name))?;
            ensure!(
                observation.motor_torque.len() == self.config.driven_motor_count(),
                "{}: cannot read torque from every motor",
                self.name
            );
            self.powered_at_start = observation.motor_torque.iter().any(|(_, enabled)| *enabled);
            ensure!(
                !self.powered_at_start
                    || observation.motor_torque.iter().all(|(_, enabled)| *enabled),
                "{}: some motors have torque and others do not",
                self.name
            );
            if let Some(issue) = observation.health_issue {
                anyhow::bail!("{}: {issue}", self.name);
            }
            observation.feedback
        } else {
            self.plant
                .preflight()
                .with_context(|| format!("{}: preflight failed", self.name))?;
            self.plant
                .read_feedback()
                .with_context(|| format!("{}: cannot read feedback", self.name))?
        };
        feedback
            .measured_positions(&self.config)
            .with_context(|| format!("{}: invalid feedback", self.name))?;
        if let Some(fault) = feedback.fault {
            anyhow::bail!("{}: {fault}", self.name);
        }
        Ok(())
    }
}

pub fn validate_control_group_configs<'a>(
    control_groups: impl IntoIterator<Item = (&'a str, &'a ControllerConfig)>,
) -> anyhow::Result<()> {
    let mut frequency = None;
    let mut mobile_base = None;
    let mut missing_mount = None;
    let mut count = 0;
    for (name, config) in control_groups {
        let (first_name, first_frequency) =
            *frequency.get_or_insert((name, config.frequency_hertz));
        ensure!(
            (config.frequency_hertz - first_frequency).abs() <= f64::EPSILON,
            "Control groups in one controller must share a control frequency: {first_name} uses {first_frequency} Hz, {name} uses {} Hz",
            config.frequency_hertz
        );
        if config.is_planar_base() {
            ensure!(
                mobile_base.replace(name).is_none(),
                "A controller can have only one planar base"
            );
        }
        if !config.has_group_clearance() {
            missing_mount = Some(name);
        }
        count += 1;
    }
    if count > 1
        && let (Some(base), Some(group)) = (mobile_base, missing_mount)
    {
        anyhow::bail!(
            "Control group {group} on mobile base {base} requires an explicit base pose and collision model"
        );
    }
    Ok(())
}

pub fn validate_group_pacing<'a>(
    control_groups: impl IntoIterator<Item = (&'a str, Pacing)>,
) -> anyhow::Result<()> {
    let mut control_groups = control_groups.into_iter();
    if let Some((first_name, first_pacing)) = control_groups.next() {
        for (name, pacing) in control_groups {
            ensure!(
                pacing == first_pacing,
                "Control groups in one controller must share a pacing mode: {first_name} uses {first_pacing:?}, {name} uses {pacing:?}"
            );
        }
    }
    Ok(())
}

// INVARIANT: Read every control group before stepping shared group trajectories once, then command every control group. All members must share a frequency and compatible pacing.
pub fn run_control_groups<P: Plant>(
    control_groups: &mut [ControlGroupSetup<P>],
    run_for: Option<Duration>,
    shutdown_requested: &AtomicBool,
) -> Vec<(String, Report)> {
    let names: Vec<String> = control_groups
        .iter()
        .map(|control_group| control_group.name.clone())
        .collect();
    let failed = |reason: String| -> Vec<(String, Report)> {
        names
            .iter()
            .map(|name| {
                let mut report = Report::empty();
                report.trip = Some(reason.clone());
                (name.clone(), report)
            })
            .collect()
    };
    if let Err(error) = validate_control_group_configs(
        control_groups
            .iter()
            .map(|control_group| (control_group.name.as_str(), &control_group.config)),
    )
    .and_then(|()| {
        validate_group_pacing(
            control_groups
                .iter()
                .map(|control_group| (control_group.name.as_str(), control_group.plant.pacing())),
        )
    }) {
        return failed(error.to_string());
    }
    let control_group_count = control_groups.len();
    let mut runners = Vec::new();
    for control_group in control_groups.iter_mut() {
        let trace_directory = control_group
            .config
            .control_group_trace_directory(&control_group.name, control_group_count);
        match runner_for(
            &control_group.name,
            &mut control_group.plant,
            &mut control_group.endpoint,
            &control_group.config,
            Some(&trace_directory),
            control_group.trajectory_tracking,
        ) {
            Ok(runner) => runners.push((runner, control_group.powered_at_start)),
            Err(report) => {
                return failed(report.trip.unwrap_or_else(|| {
                    format!("Control group {} did not start", control_group.name)
                }));
            }
        }
    }
    for index in 0..runners.len() {
        let (started, remaining) = runners.split_at_mut(index);
        let (runner, powered_at_start) = &mut remaining[0];
        if *powered_at_start
            && let Err(error) = runner.adopt_startup_hold(&mut || {
                started
                    .iter_mut()
                    .try_for_each(|(control_group, _)| control_group.startup_heartbeat())
            })
        {
            return failed(format!(
                "Control group {} could not start supervision: {error:#}",
                runner.name
            ));
        }
    }
    let runners = runners.into_iter().map(|(runner, _)| runner).collect();
    names
        .into_iter()
        .zip(run_runners(runners, run_for, shutdown_requested, None))
        .collect()
}

fn admission_cores<'a, P: Plant>(
    runners: &'a mut [Runner<'_, P>],
) -> BTreeMap<&'a str, &'a mut ControlGroupCore> {
    runners
        .iter_mut()
        .map(|runner| {
            let core = runner.state.control_group();
            if let Some(collision) = &mut core.group_collision {
                collision.gripper_angle = runner.feedback.gripper_angle;
            }
            (runner.name.as_str(), core)
        })
        .collect()
}

// CONSTRAINT: Apply what the control groups' readers have asked since the last cycle, answering each.
// Missing requests wait for the next cycle. The batch yields at its time budget
// or 64 requests per control group, whichever comes first. Round-robin admission
// resumes at the next control group so one busy inbox cannot starve another. An individual
// request is not preemptible; its work must still fit the control budget.
fn serve_requests<P: Plant>(
    runners: &mut [Runner<'_, P>],
    budget: Duration,
    next_request_control_group: &mut usize,
    clearance: &mut GroupClearanceWorker,
) {
    let began = Instant::now();
    let mut consecutive_empty_inboxes = 0;
    'requests: for _ in 0..MAXIMUM_REQUESTS_PER_CYCLE {
        for _ in 0..runners.len() {
            let index = *next_request_control_group;
            *next_request_control_group = (index + 1) % runners.len();
            let Some(request) = runners[index].inbox.next() else {
                consecutive_empty_inboxes += 1;
                if consecutive_empty_inboxes == runners.len() {
                    break 'requests;
                }
                continue;
            };
            consecutive_empty_inboxes = 0;
            match request {
                ControlGroupRequest::Single(
                    SingleControlGroupRequest::ControlHandoffReadiness { reply },
                ) if clearance.pending_for(&runners[index].name) => {
                    let _ = reply.send(Ok(false));
                }
                ControlGroupRequest::Single(SingleControlGroupRequest::Submit {
                    command,
                    fencing_token,
                    trace_context,
                    now,
                    reply,
                }) if matches!(command.as_ref(), Command::Move { .. }) => {
                    let control_group = runners[index].name.clone();
                    clearance.apply_direct_move(
                        control_group,
                        *command,
                        fencing_token,
                        trace_context,
                        now,
                        reply,
                        admission_cores(runners),
                    );
                }
                ControlGroupRequest::Single(request) => {
                    clearance.invalidate(Some(&runners[index].name));
                    apply_control_group_request(request, runners[index].state.control_group());
                }
                ControlGroupRequest::Group(request) => {
                    clearance.apply(request, admission_cores(runners));
                }
            }
            if began.elapsed() >= budget {
                break 'requests;
            }
        }
    }
    clearance.finish(|| admission_cores(runners));
}

fn shutdown_every_control_group<P: Plant>(runners: &mut [Runner<'_, P>]) {
    for runner in runners {
        let _ = runner
            .state
            .control_group()
            .submit(Command::Shutdown, Now::current());
    }
}

fn run_runners<P: Plant>(
    mut runners: Vec<Runner<'_, P>>,
    run_for: Option<Duration>,
    shutdown_requested: &AtomicBool,
    disconnected: Option<&AtomicBool>,
) -> Vec<Report> {
    let mut guard = InterGroupGuard::for_runners(&runners);
    run_runner_cycles(
        &mut runners,
        run_for,
        shutdown_requested,
        disconnected,
        guard.as_mut(),
    );
    if let Some(mut guard) = guard {
        guard.log_misses();
    }
    runners
        .into_iter()
        .map(|mut runner| {
            if runner.startup_hold.is_some() {
                runner.fail_enable(
                    "Controller stopped before startup hold was confirmed",
                    Now::current(),
                );
            }
            if disconnected.is_some()
                && shutdown_requested.load(Ordering::Acquire)
                && !runner.state.core.shutdown_finished()
            {
                runner.report.trip.get_or_insert_with(|| {
                    "Controller shutdown incomplete: torque release was not confirmed".into()
                });
            }
            runner.report.trace = runner.trace.map(crate::trace::TraceWriter::finish);
            runner.report
        })
        .collect()
}

#[allow(
    clippy::too_many_lines,
    reason = "Keep the shared timer and the two cycle halves together."
)]
fn run_runner_cycles<P: Plant>(
    runners: &mut [Runner<'_, P>],
    run_for: Option<Duration>,
    shutdown_requested: &AtomicBool,
    disconnected: Option<&AtomicBool>,
    mut check: Option<&mut InterGroupGuard>,
) {
    let Some(first) = runners.first() else {
        return;
    };
    let nominal_cycle = first.config.control_timing.period;
    let deadline = runners
        .iter()
        .map(|runner| runner.config.control_timing.deadline)
        .min()
        .unwrap_or(first.config.control_timing.deadline);
    let started = Instant::now();
    // CONSTRAINT: Simulators set the pace themselves: with them the loop does not sleep, each
    // cycle lasts the nominal period, and wall time cannot miss a deadline.
    let pacing = first.pacing();
    let mut timer = CycleTimer::start(nominal_cycle, deadline);
    let mut groups: Vec<ActiveGroup> = Vec::new();
    let mut next_request_control_group = 0;
    let mut clearance = GroupClearanceWorker::new();
    let mut ended = vec![false; runners.len()];
    // WHY: Kept across cycles so a cycle allocates nothing for them.
    let mut begun: Vec<Option<PendingCycle>> = Vec::with_capacity(runners.len());
    let mut prepared: Vec<Option<PreparedCycle>> = Vec::with_capacity(runners.len());
    let mut group_steps = Vec::with_capacity(runners.len());
    let mut group_writes = Vec::with_capacity(runners.len());
    let mut group_feedback =
        Vec::with_capacity(runners.iter().map(|runner| runner.config.joint_count).sum());
    let mut diagnostics = if pacing.is_set_by_replies() {
        None
    } else {
        diagnostics::Diagnostics::start(runners.iter().map(|runner| runner.config.joint_count))
    };
    if !pacing.is_set_by_replies() {
        crate::cycle::request_realtime_scheduling();
    }
    // WHY: A signal gives each group time to complete the same shutdown as the Shutdown command.
    let mut signal_deadline: Option<Instant> = None;
    while run_for.is_none_or(|duration| started.elapsed() < duration)
        && signal_deadline.is_none_or(|limit| Instant::now() < limit)
        && disconnected.is_none_or(|flag| !flag.load(Ordering::Acquire))
        && ended.contains(&false)
    {
        if signal_deadline.is_none() && shutdown_requested.load(Ordering::Relaxed) {
            signal_deadline = Some(Instant::now() + SHUTDOWN_TIMEOUT);
            clearance.invalidate(None);
            shutdown_every_control_group(runners);
        }
        let requests_began = Instant::now();
        // WHY: Reserve the bulk of the cycle for feedback, safety checks and writes.
        serve_requests(
            runners,
            nominal_cycle / 10,
            &mut next_request_control_group,
            &mut clearance,
        );
        let requests_seconds = requests_began.elapsed().as_secs_f64();
        let timer_wait_began = Instant::now();
        let (cycle, deadline_missed) = if pacing.is_set_by_replies() {
            if pacing == Pacing::RepliesAtClockSpeed {
                // CONSTRAINT: Simulated time follows the clock; a simulator slower than that
                // simply makes the cycles late, which no deadline judges.
                let _ = timer.tick();
            }
            (nominal_cycle, None)
        } else {
            match timer.tick() {
                Ok(cycle) => (cycle, None),
                Err(missed) => (
                    missed.cycle,
                    Some(deadline_missed_message(missed.cycle, host_load_averages())),
                ),
            }
        };
        let timer_wait_seconds = timer_wait_began.elapsed().as_secs_f64();
        for runner in runners.iter_mut() {
            runner.timings = crate::trace::CycleTimings {
                requests_seconds,
                timer_wait_seconds,
                actual_cycle_seconds: cycle.as_secs_f64(),
                ..Default::default()
            };
        }
        let mut restart_timer = false;
        begun.clear();
        for (index, runner) in runners.iter_mut().enumerate() {
            if ended[index] {
                runner.fresh_feedback = false;
                // CONSTRAINT: A simulator shared with control groups still running waits for this
                // control group's step too; a control group that is done keeps time moving.
                let _ = runner.advance_plant(nominal_cycle.as_secs_f64());
                begun.push(None);
                continue;
            }
            match runner.begin_cycle(cycle, deadline_missed.clone()) {
                Begun::Done(flow, restart) => {
                    restart_timer |= restart;
                    ended[index] = matches!(flow, Flow::End);
                    begun.push(None);
                }
                Begun::Pending(pending) => begun.push(Some(pending)),
            }
        }
        form_groups(runners, &mut groups);
        step_groups(
            runners,
            &mut groups,
            &begun,
            &mut group_steps,
            &mut group_feedback,
        );
        group_writes.clear();
        group_writes.resize_with(runners.len(), || None);
        if let Some(check) = check.as_deref_mut() {
            check.begin_cycle();
        }
        prepared.clear();
        prepared.resize_with(runners.len(), || None);
        for (index, pending) in begun.drain(..).enumerate() {
            if let Some(pending) = pending {
                let group_reference = group_steps[index].as_ref().map(|result| {
                    result
                        .as_ref()
                        .map(|index| groups[index.group].member_reference(index.member))
                });
                let finished = if let Some(check) = check.as_deref_mut() {
                    let (before, current_and_after) = runners.split_at_mut(index);
                    let (runner, after) = current_and_after.split_at_mut(1);
                    prepared[index] = Some(runner[0].prepare_cycle_checked(
                        pending,
                        group_reference,
                        |name, state, feedback| {
                            check.check(name, state, feedback, before.iter().chain(after.iter()))
                        },
                    ));
                    continue;
                } else {
                    runners[index].finish_cycle(pending, group_reference)
                };
                restart_timer |= finished.restart_timer;
                ended[index] = matches!(finished.flow, Flow::End);
                group_writes[index] = finished.group_write;
            }
        }
        if let Some(check) = check.as_deref_mut() {
            check.check_candidates(runners, &mut prepared);
            for (index, cycle) in prepared.drain(..).enumerate() {
                if let Some(cycle) = cycle {
                    let finished = runners[index].finish_prepared_cycle(cycle);
                    restart_timer |= finished.restart_timer;
                    ended[index] = matches!(finished.flow, Flow::End);
                    group_writes[index] = finished.group_write;
                }
            }
        }
        confirm_group_writes(runners, &mut groups, &mut group_writes);
        if let Some(check) = check.as_deref_mut() {
            check.maybe_log_misses();
        }
        settle_groups(runners, &mut groups);
        if let Some(diagnostics) = diagnostics.as_mut() {
            diagnostics.observe(
                cycle,
                deadline_missed.is_some(),
                runners.iter().zip(&ended).map(|(runner, ended)| {
                    match (*ended, runner.fresh_feedback) {
                        (true, _) => FeedbackState::Finished,
                        (false, true) => FeedbackState::Fresh(
                            &runner.feedback.positions,
                            runner
                                .state
                                .powered()
                                .then_some(runner.state.previous_command.as_slice()),
                        ),
                        (false, false) => FeedbackState::Unavailable,
                    }
                }),
            );
        }
        if restart_timer {
            timer.restart();
        }
    }
}

#[cfg(test)]
mod deadline_message_tests {
    use super::*;

    #[test]
    fn a_missed_deadline_names_the_host_load_when_known() {
        let message = deadline_missed_message(Duration::from_millis(221), Some([4.8, 4.4, 4.5]));
        assert_eq!(
            message,
            "Loop deadline missed: 221ms (host load averages 1/5/15 min: 4.80 4.40 4.50)"
        );
        assert_eq!(
            deadline_missed_message(Duration::from_millis(221), None),
            "Loop deadline missed: 221ms"
        );
        #[cfg(feature = "host")]
        assert!(host_load_averages().is_some());
    }
}

#[cfg(test)]
mod connected_shutdown_tests {
    use super::*;
    use crate::plant::NoPhysicsStandIn;

    #[test]
    fn a_lost_cloud_link_cannot_report_an_unfinished_shutdown_as_successful() {
        let config = ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let plant = NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02);
        let (_returned, samples) = std::sync::mpsc::channel();
        let (_handle, endpoint) = ControllerEndpoint::channel(samples, |_| {}, |_| {});
        let mut control_group = ControlGroupSetup::new("arm".into(), config, plant, endpoint);

        let report = run_connected_control_group(
            &mut control_group,
            &AtomicBool::new(true),
            &AtomicBool::new(true),
        );
        assert_eq!(
            report.trip.as_deref(),
            Some("Controller shutdown incomplete: torque release was not confirmed")
        );
    }
}
