use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use super::{Begun, BusRecovery, Flow, Runner, runner_for};
use crate::config::{ControllerConfig, EnableChecks};
use crate::control_group::Now;
use crate::control_link::Link;
use crate::control_loop::group::{ActiveGroup, confirm_group_writes, form_groups, step_groups};
use crate::plant::{Feedback, Pacing, Plant, PlantWritePermit, RecoveryObservation};
use hebbian_contracts::{Command, ControlGroupMode};
#[path = "inter_group_tests.rs"]
mod inter_group_tests;

#[derive(Default, Clone)]
struct Calls {
    enable: Arc<AtomicU32>,
    release: Arc<AtomicU32>,
    guard_start: Arc<AtomicU32>,
    recovery_hold: Arc<AtomicU32>,
    position_writes: Arc<AtomicU32>,
    gripper_writes: Arc<AtomicU32>,
    joint_write_log: Arc<std::sync::Mutex<Vec<inter_group_tests::ObservedWrite>>>,
}

fn count(counter: &Arc<AtomicU32>) -> u32 {
    counter.load(Ordering::SeqCst)
}

#[derive(Default)]
struct FollowWrites {
    delay_target_one_write: bool,
    fail_first_advanced_hold: bool,
    queued_target: Option<Vec<f64>>,
}

struct ScriptedPlant {
    pacing: Pacing,
    readings: VecDeque<Feedback>,
    last: Feedback,
    heartbeat_fails: bool,
    position_write_fails: bool,
    follow_writes: Option<FollowWrites>,
    release_fails: bool,
    unanswered_reads: u32,
    recovery_unanswered_reads: u32,
    recovery_torque: Vec<bool>,
    calls: Calls,
}

impl ScriptedPlant {
    fn new(readings: Vec<Feedback>, calls: &Calls) -> Self {
        Self {
            pacing: Pacing::Clock,
            last: readings[0].clone(),
            readings: readings.into(),
            heartbeat_fails: false,
            position_write_fails: false,
            follow_writes: None,
            release_fails: false,
            unanswered_reads: 0,
            recovery_unanswered_reads: 0,
            recovery_torque: vec![true, true],
            calls: calls.clone(),
        }
    }
}

impl Plant for ScriptedPlant {
    fn pacing(&self) -> Pacing {
        self.pacing
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        if self.unanswered_reads > 0 {
            self.unanswered_reads -= 1;
            anyhow::bail!("no answer");
        }
        if let Some(next) = self.readings.pop_front() {
            self.last = next;
        }
        feedback.clone_from(&self.last);
        Ok(())
    }

    fn command(
        &mut self,
        _permit: &PlantWritePermit,
        positions: &[f64],
        _seconds: f64,
    ) -> anyhow::Result<()> {
        self.calls.position_writes.fetch_add(1, Ordering::SeqCst);
        if let Some(follow) = &mut self.follow_writes {
            let injected_failure = follow.fail_first_advanced_hold
                && positions == self.last.positions
                && positions[0] > 0.4;
            self.calls
                .joint_write_log
                .lock()
                .unwrap()
                .push(inter_group_tests::ObservedWrite {
                    measured: self.last.positions.clone(),
                    target: positions.to_owned(),
                    accepted: !injected_failure && !self.position_write_fails,
                });
            if injected_failure {
                follow.fail_first_advanced_hold = false;
                anyhow::bail!("injected failure of a measured hold write");
            }
            if !self.position_write_fails {
                if follow.delay_target_one_write {
                    if let Some(previous) = follow.queued_target.replace(positions.to_owned()) {
                        self.last.positions = previous;
                    }
                } else {
                    self.last.positions.clone_from_slice(positions);
                }
            }
        }
        anyhow::ensure!(!self.position_write_fails, "position write failed");
        Ok(())
    }

    fn command_gripper(&mut self, _permit: &PlantWritePermit, _angle: f64) -> anyhow::Result<()> {
        self.calls.gripper_writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn enable(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.calls.enable.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn release(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.calls.release.fetch_add(1, Ordering::SeqCst);
        anyhow::ensure!(!self.release_fails, "bus lost during release");
        Ok(())
    }

    fn start_guard(&mut self) -> anyhow::Result<()> {
        self.calls.guard_start.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn heartbeat(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.heartbeat_fails, "the guard is gone");
        Ok(())
    }

    fn observe_recovery(&mut self) -> anyhow::Result<RecoveryObservation> {
        if self.recovery_unanswered_reads > 0 {
            self.recovery_unanswered_reads -= 1;
            return Err(crate::plant::CommunicationFailure("no answer".into()).into());
        }
        Ok(RecoveryObservation {
            feedback: self.read_feedback()?,
            motor_torque: self
                .recovery_torque
                .iter()
                .enumerate()
                .map(|(index, enabled)| (u8::try_from(index + 1).unwrap(), *enabled))
                .collect(),
            health_issue: None,
        })
    }

    fn hold_recovery(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<RecoveryObservation> {
        self.calls.recovery_hold.fetch_add(1, Ordering::SeqCst);
        let observation = self.observe_recovery()?;
        anyhow::ensure!(
            observation.motor_torque.iter().all(|(_, enabled)| *enabled),
            "A motor has no torque"
        );
        Ok(observation)
    }

    fn enable_recovery(
        &mut self,
        _permit: &PlantWritePermit,
        _drift_limit_radians: f64,
    ) -> anyhow::Result<RecoveryObservation> {
        self.calls.enable.fetch_add(1, Ordering::SeqCst);
        self.recovery_torque.fill(true);
        self.observe_recovery()
    }
}

fn at(positions: [f64; 2]) -> Feedback {
    Feedback {
        positions: positions.to_vec(),
        velocities: vec![0.0; 2],
        efforts: vec![0.0; 2],
        ..Feedback::default()
    }
}

fn config(test_name: &str) -> ControllerConfig {
    let mut config = ControllerConfig::parse(crate::config::TEST_CONFIG)
        .unwrap()
        .into_input();
    config.enable_checks = Some(EnableChecks {
        preflight_drift_limit_radians: 0.02,
        enable_drift_limit_radians: 0.05,
    });
    config.trace_directory = std::env::temp_dir()
        .join(format!("runner-{test_name}-{}", std::process::id()))
        .to_string_lossy()
        .into_owned();
    ControllerConfig::try_from(config).unwrap()
}

struct TestLink {
    link: Link,
    endpoint: std::cell::RefCell<Option<crate::controller_endpoint::ControllerEndpoint>>,
}
impl std::ops::Deref for TestLink {
    type Target = Link;
    fn deref(&self) -> &Link {
        &self.link
    }
}
fn test_link(config: &ControllerConfig) -> TestLink {
    let (link, endpoint) = Link::new(
        config,
        std::sync::Arc::new(crate::motion_authority::MotionAuthority::new()),
    )
    .unwrap();
    TestLink {
        link,
        endpoint: std::cell::RefCell::new(Some(endpoint)),
    }
}

fn runner<'a>(
    plant: &'a mut ScriptedPlant,
    config: &'a ControllerConfig,
    link: &'a TestLink,
) -> Runner<'a, ScriptedPlant> {
    let Ok(runner) = runner_for(
        "arm",
        plant,
        &mut link.endpoint.borrow_mut(),
        config,
        Some(std::path::Path::new(&config.trace_directory)),
        super::super::TrajectoryTracking::default(),
    ) else {
        panic!("the runner starts");
    };
    runner
}

fn wait_for_enable(
    runner: &mut Runner<'_, ScriptedPlant>,
    command_id: &str,
) -> hebbian_contracts::CommandRecord {
    for _ in 0..100 {
        let record = runner.state.core.record(command_id).unwrap();
        if !record.is_pending() {
            return record.clone();
        }
        let Begun::Done(_, _) = runner.begin_cycle(runner.config.control_timing.period, None)
        else {
            panic!("Enable must confirm before commanding joints");
        };
    }
    panic!("Enable did not finish");
}

fn request_enable(runner: &mut Runner<'_, ScriptedPlant>) -> hebbian_contracts::CommandId {
    runner
        .state
        .control_group()
        .submit(Command::Enable, Now::current())
        .unwrap()
        .command_id
}

fn enabling_error(mut readings: Vec<Feedback>, test_name: &str) -> (String, Calls) {
    readings.insert(0, readings[0].clone());
    let calls = Calls::default();
    let config = config(test_name);
    let mut plant = ScriptedPlant::new(readings, &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    let command_id = request_enable(&mut runner);
    let record = wait_for_enable(&mut runner, &command_id);
    assert_eq!(
        record.outcome(),
        Some(hebbian_contracts::CommandOutcome::Failed)
    );
    let refusal = record
        .detail()
        .unwrap()
        .strip_prefix("Enable failed: ")
        .unwrap()
        .to_owned();
    (refusal, calls)
}

#[test]
fn a_joint_outside_its_limits_refuses_the_enable_before_any_torque() {
    let (refusal, calls) = enabling_error(vec![at([0.0, 0.0]), at([2.5, 0.0])], "limits");
    assert!(refusal.contains("outside its limits"), "{refusal}");
    assert_eq!(count(&calls.enable), 0);
    assert_eq!(count(&calls.guard_start), 0);
}

#[test]
fn an_arm_that_moves_during_the_preflight_is_refused_with_the_guard_started_but_no_torque() {
    let (refusal, calls) = enabling_error(
        vec![at([0.0, 0.0]), at([0.0, 0.0]), at([0.1, 0.0])],
        "preflight-drift",
    );
    assert_eq!(refusal, "Moved during preflight");
    assert_eq!(count(&calls.guard_start), 1);
    assert_eq!(count(&calls.enable), 0);
}

#[test]
fn an_arm_that_moves_while_torque_goes_on_is_refused() {
    let (refusal, calls) = enabling_error(
        vec![
            at([0.0, 0.0]),
            at([0.0, 0.0]),
            at([0.0, 0.0]),
            at([0.2, 0.0]),
        ],
        "enable-drift",
    );
    assert_eq!(refusal, "Moved during enable");
    assert_eq!(count(&calls.enable), 1);
}

#[test]
fn drift_after_the_first_good_enable_sample_releases_torque_without_following_it() {
    let calls = Calls::default();
    let config = config("startup-hold-drift");
    let mut plant = ScriptedPlant::new(
        vec![
            at([0.0, 0.0]),
            at([0.0, 0.0]),
            at([0.0, 0.0]),
            at([0.0, 0.0]),
            at([0.0, 0.0]),
            at([0.06, 0.0]),
        ],
        &calls,
    );
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    let command_id = request_enable(&mut runner);
    wait_for_enable(&mut runner, &command_id);
    assert_eq!(count(&calls.enable), 1);
    assert_eq!(count(&calls.release), 1);
    assert_eq!(count(&calls.position_writes), 0);
    assert!(!runner.state.powered());
}

#[test]
fn a_servo_fault_reported_with_the_enable_reading_refuses_it() {
    let mut faulty = at([0.0, 0.0]);
    faulty.fault = Some("1: voltage".into());
    let (refusal, _) = enabling_error(
        vec![at([0.0, 0.0]), at([0.0, 0.0]), at([0.0, 0.0]), faulty],
        "enable-fault",
    );
    assert!(refusal.contains("Enable not confirmed"), "{refusal}");
}

#[test]
fn a_refused_enable_releases_whatever_the_attempt_left_on_and_fails_the_command() {
    let calls = Calls::default();
    let config = config("refused-enable");
    let mut plant =
        ScriptedPlant::new(vec![at([0.0, 0.0]), at([0.0, 0.0]), at([2.5, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    let command_id = request_enable(&mut runner);
    wait_for_enable(&mut runner, &command_id);
    assert_eq!(count(&calls.release), 1);
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disabled
    );
    assert!(!runner.state.powered());
}

#[test]
fn a_clean_enable_turns_torque_on_once_and_powers_the_loop_up() {
    let calls = Calls::default();
    let config = config("clean-enable");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    let command_id = request_enable(&mut runner);
    let Begun::Done(_, _) = runner.begin_cycle(config.control_timing.period, None) else {
        panic!("The first observation must leave startup hold pending");
    };
    assert!(runner.state.core.record(&command_id).unwrap().is_pending());
    assert_eq!(count(&calls.enable), 1);
    assert_eq!(count(&calls.position_writes), 0);
    let record = wait_for_enable(&mut runner, &command_id);
    assert_eq!(
        record.outcome(),
        Some(hebbian_contracts::CommandOutcome::Completed)
    );
    assert_eq!(count(&calls.enable), 1);
    assert!(runner.state.powered());
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Holding
    );
}

fn powered_runner<'a>(
    plant: &'a mut ScriptedPlant,
    config: &'a ControllerConfig,
    link: &'a TestLink,
) -> Runner<'a, ScriptedPlant> {
    let angle = plant.last.gripper_angle;
    let mut runner = runner(plant, config, link);
    runner.state.power_up(&[0.0, 0.0], angle);
    runner
        .state
        .control_group()
        .enabled(&[0.0, 0.0], angle, Now::current());
    runner
}

#[test]
fn a_bus_failure_while_enabled_is_waited_out_with_the_guard_still_heard() {
    let calls = Calls::default();
    let config = config("patience");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    runner.bus_failed(&anyhow::anyhow!("no answer"), Now::current());
    assert!(runner.state.powered());
    assert!(runner.report.trip.is_none());
    assert_eq!(count(&calls.release), 0);
}

#[test]
fn a_lost_bus_recovers_a_verified_hold_without_releasing_torque() {
    let calls = Calls::default();
    let config = config("bus-recovery");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let cycles_in_grace = 49;
    let failed_reconnections = 3;
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    runner.plant.unanswered_reads = cycles_in_grace + 1 + failed_reconnections;
    let cycle = |runner: &mut Runner<'_, ScriptedPlant>| {
        if let Begun::Done(flow, _) = runner.begin_cycle(Duration::from_millis(10), None) {
            assert!(matches!(flow, Flow::Continue), "the run goes on");
        }
    };
    for _ in 0..cycles_in_grace {
        cycle(&mut runner);
        assert!(runner.state.powered(), "still holding within the grace");
    }
    cycle(&mut runner);
    assert!(!runner.state.powered());
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disconnected
    );
    assert_eq!(count(&calls.release), 0);
    assert!(
        runner
            .report
            .trip
            .as_deref()
            .is_some_and(|trip| trip.contains("no answer"))
    );
    let refusal = runner
        .state
        .control_group()
        .submit(Command::Enable, Now::current())
        .unwrap_err();
    assert!(
        refusal.detail.contains("disconnected"),
        "{}",
        refusal.detail
    );

    for _ in 0..failed_reconnections {
        cycle(&mut runner);
        assert_eq!(
            runner.state.control_group().mode(),
            ControlGroupMode::Disconnected
        );
    }
    cycle(&mut runner);
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disconnected
    );
    std::thread::sleep(Duration::from_millis(120));
    cycle(&mut runner);
    assert_eq!(count(&calls.release), 0);
    assert_eq!(count(&calls.enable), 0);
    assert!(runner.state.powered());
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Holding
    );
}

#[test]
fn disabled_reconnection_reports_only_a_new_validated_measurement_as_live() {
    let calls = Calls::default();
    let config = config("disabled-reconnection");
    let mut initial = at([0.1, 0.2]);
    initial.source_frame_id = Some(uuid::Uuid::new_v4().try_into().unwrap());
    let mut invalid = at([0.3, 0.4]);
    invalid.velocities.clear();
    let recovered_frame = uuid::Uuid::new_v4().try_into().unwrap();
    let mut recovered = at([0.5, 0.6]);
    recovered.source_frame_id = Some(recovered_frame);
    let mut plant = ScriptedPlant::new(
        vec![initial, at([0.2, 0.3]), invalid, at([0.4, 0.5]), recovered],
        &calls,
    );
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.bus_lost(&anyhow::anyhow!("no answer"), Now::current());
    let next_sample = |runner: &mut Runner<'_, ScriptedPlant>| {
        runner.begin_cycle(config.control_timing.period, None);
        link.handle()
            .wait_for_recent_report(Duration::from_secs(1))
            .unwrap()
    };
    for _ in 0..3 {
        let sample = next_sample(&mut runner);
        assert!(sample.idle_disconnected());
        assert_eq!(sample.positions, [0.1, 0.2]);
        assert!(sample.source_frame_id.is_none());
    }
    let sample = next_sample(&mut runner);
    assert_eq!(sample.mode, ControlGroupMode::Reconnected);
    assert_eq!(sample.positions, [0.5, 0.6]);
    assert_eq!(sample.source_frame_id, Some(recovered_frame));
    assert_eq!(count(&calls.enable), 0);
    assert_eq!(count(&calls.position_writes), 0);
}

#[test]
fn only_bus_loss_while_disabled_is_idle_for_replacement() {
    let calls = Calls::default();
    let config = config("disconnected-handoff");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.bus_lost(&anyhow::anyhow!("no answer"), Now::current());
    let mut powering_off = at([0.0, 0.0]);
    powering_off.fault = Some("low voltage".into());
    runner.publish(&powering_off, 0.01, false);
    let sample = link
        .handle()
        .wait_for_recent_report(Duration::from_secs(1))
        .unwrap();
    assert!(sample.idle_disconnected());
}

#[test]
fn powered_startup_verifies_the_hold_before_accepting_motion() {
    let calls = Calls::default();
    let config = config("powered-startup");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.adopt_startup_hold(&mut || Ok(())).unwrap();
    runner.begin_cycle(Duration::from_millis(10), None);
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disconnected
    );
    let sample = link
        .handle()
        .wait_for_recent_report(Duration::from_secs(1))
        .unwrap();
    assert_eq!(sample.mode, ControlGroupMode::Disconnected);
    assert!(!sample.idle_disconnected());
    assert_eq!(count(&calls.guard_start), 1);
    assert_eq!(count(&calls.recovery_hold), 1);
    std::thread::sleep(Duration::from_millis(120));
    runner.begin_cycle(Duration::from_millis(10), None);
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Holding
    );
    assert_eq!(count(&calls.release), 0);
    assert_eq!(count(&calls.enable), 0);
}

#[test]
fn another_communication_failure_during_recovery_retries_the_full_hold_check() {
    let calls = Calls::default();
    let config = config("recovery-disconnect");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    for _ in 0..50 {
        runner.bus_failed(&anyhow::anyhow!("no answer"), Now::current());
    }
    runner.plant.recovery_unanswered_reads = 1;
    runner.begin_cycle(Duration::from_millis(10), None);
    assert!(matches!(runner.recovery, BusRecovery::Reconnecting));
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disconnected
    );
    runner.begin_cycle(Duration::from_millis(10), None);
    assert!(matches!(runner.recovery, BusRecovery::VerifyingHold { .. }));
    runner.plant.recovery_unanswered_reads = 1;
    runner.begin_cycle(Duration::from_millis(10), None);
    assert!(matches!(runner.recovery, BusRecovery::Reconnecting));
    runner.begin_cycle(Duration::from_millis(10), None);
    assert!(matches!(runner.recovery, BusRecovery::VerifyingHold { .. }));
    std::thread::sleep(Duration::from_millis(120));
    runner.begin_cycle(Duration::from_millis(10), None);
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Holding
    );
    assert_eq!(count(&calls.release), 0);
    assert_eq!(count(&calls.enable), 0);
}

#[test]
fn an_out_of_limits_reconnection_never_commands_a_recovery_hold() {
    let calls = Calls::default();
    let config = config("recovery-outside-limits");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    for _ in 0..50 {
        runner.bus_failed(&anyhow::anyhow!("no answer"), Now::current());
    }
    runner.plant.readings.clear();
    runner.plant.last.positions[0] =
        config.upper_limits[0] + config.joint_limit_recovery_tolerance_radians + 0.1;
    runner.begin_cycle(Duration::from_millis(10), None);
    assert!(matches!(runner.recovery, BusRecovery::AwaitingApproval(_)));
    assert_eq!(count(&calls.recovery_hold), 0);
    assert_eq!(count(&calls.release), 0);
    assert_eq!(count(&calls.enable), 0);
}

#[test]
fn a_reconnected_bus_with_a_motor_unpowered_does_not_resume_or_release() {
    let calls = Calls::default();
    let config = config("mixed-torque-recovery");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    runner.plant.recovery_torque[1] = false;
    for _ in 0..50 {
        runner.bus_failed(&anyhow::anyhow!("no answer"), Now::current());
    }
    for _ in 0..3 {
        runner.begin_cycle(Duration::from_millis(10), None);
    }
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disconnected
    );
    assert!(!runner.state.powered());
    assert!(matches!(
        &runner.recovery,
        BusRecovery::AwaitingApproval(issue) if issue.motors_without_torque == [2]
    ));
    assert_eq!(count(&calls.release), 0);
    assert_eq!(count(&calls.enable), 0);

    let record = runner
        .state
        .control_group()
        .submit(Command::ApproveRecovery, Now::current())
        .unwrap();
    runner.begin_cycle(Duration::from_millis(10), None);
    assert_eq!(count(&calls.enable), 1);
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disconnected
    );
    std::thread::sleep(Duration::from_millis(120));
    runner.begin_cycle(Duration::from_millis(10), None);
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Holding
    );
    assert_eq!(
        runner
            .state
            .control_group()
            .record(&record.command_id)
            .unwrap()
            .outcome(),
        Some(hebbian_contracts::CommandOutcome::Completed)
    );
    assert_eq!(count(&calls.release), 0);
}

#[test]
fn stopping_an_approved_recovery_keeps_the_arm_paused() {
    let calls = Calls::default();
    let config = config("stop-recovery");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    runner.plant.recovery_torque[1] = false;
    for _ in 0..50 {
        runner.bus_failed(&anyhow::anyhow!("no answer"), Now::current());
    }
    runner.begin_cycle(Duration::from_millis(10), None);
    let approval = runner
        .state
        .control_group()
        .submit(Command::ApproveRecovery, Now::current())
        .unwrap();
    runner.begin_cycle(Duration::from_millis(10), None);
    runner
        .state
        .control_group()
        .submit(Command::Stop, Now::current())
        .unwrap();
    runner.begin_cycle(Duration::from_millis(10), None);
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disconnected
    );
    assert_eq!(
        runner
            .state
            .control_group()
            .record(&approval.command_id)
            .unwrap()
            .outcome(),
        Some(hebbian_contracts::CommandOutcome::Failed)
    );
    assert!(matches!(runner.recovery, BusRecovery::AwaitingApproval(_)));
    assert_eq!(count(&calls.release), 0);
}

#[test]
fn a_heartbeat_that_fails_during_patience_counts_as_a_plant_failure() {
    let calls = Calls::default();
    let config = config("heartbeat");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    plant.heartbeat_fails = true;
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    runner.bus_failed(&anyhow::anyhow!("no answer"), Now::current());
    assert!(!runner.state.powered());
    assert!(
        runner
            .report
            .trip
            .as_deref()
            .is_some_and(|trip| trip.contains("the guard is gone"))
    );
    assert_eq!(count(&calls.release), 1);
}

#[test]
fn a_shutdown_at_the_rest_pose_releases_without_moving() {
    let calls = Calls::default();
    let config = config("shutdown-at-rest");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let now = Now::current();
    runner
        .state
        .control_group()
        .submit(Command::Shutdown, now)
        .unwrap();
    assert!(runner.shutdown_step(now));
    assert_eq!(count(&calls.release), 1);
    assert!(!runner.state.powered());
}

#[test]
fn a_shutdown_away_from_rest_returns_once_and_then_releases() {
    let calls = Calls::default();
    let config = config("shutdown-away");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let now = Now::current();
    runner.state.previous_command = vec![1.0, 0.0];
    runner
        .state
        .control_group()
        .submit(Command::Shutdown, now)
        .unwrap();
    assert!(!runner.shutdown_step(now), "the return to rest begins");
    assert_eq!(
        runner.state.shutdown_return,
        super::ShutdownReturn::Attempted
    );
    assert_eq!(count(&calls.release), 0);
    assert!(runner.state.powered());
    assert!(runner.shutdown_step(now), "a second attempt releases");
    assert_eq!(count(&calls.release), 1);
}

#[test]
fn shutdown_does_not_replay_a_switch_position() {
    let calls = Calls::default();
    let mut input = config("shutdown-switch").into_input();
    input.jaw_closing_axis = None;
    input.joint_count = 1;
    input.driven_joints.truncate(1);
    input.lower_limits.truncate(1);
    input.upper_limits.truncate(1);
    input.joint_effort_limits.truncate(1);
    input.command_space = Some(hebbian_contracts::CommandSpace::Binary {
        off_radians: 0.0,
        on_radians: 1.0,
    });
    let config = ControllerConfig::try_from(input).unwrap();
    let feedback = Feedback {
        positions: vec![1.0],
        velocities: vec![0.0],
        efforts: vec![0.0],
        ..Feedback::default()
    };
    let mut plant = ScriptedPlant::new(vec![feedback], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    let now = Now::current();
    runner.state.power_up(&[1.0], None);
    runner.state.control_group().enabled(&[0.0], None, now);
    runner.state.control_group().set_hold(&[1.0]);
    runner
        .state
        .control_group()
        .submit(Command::Shutdown, now)
        .unwrap();
    assert!(runner.shutdown_step(now));
    assert_eq!(count(&calls.release), 1);
    assert_eq!(count(&calls.position_writes), 0);
}

#[test]
fn shutdown_releases_instead_of_returning_to_rest_outside_joint_limits() {
    let calls = Calls::default();
    let config = config("shutdown-outside-limits");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let now = Now::current();
    runner
        .state
        .control_group()
        .enabled(&[2.05, 0.0], None, now);
    runner.state.control_group().set_hold(&[0.0, 0.0]);
    runner
        .state
        .control_group()
        .submit(Command::Shutdown, now)
        .unwrap();

    runner.shutdown_step(now);

    assert!(!runner.state.powered());
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disabled
    );
    assert_eq!(count(&calls.position_writes), 0);
    assert_eq!(count(&calls.release), 1);
}

#[test]
fn shutdown_can_return_to_a_home_pose_just_outside_joint_limits() {
    let calls = Calls::default();
    let config = config("shutdown-near-limit");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let now = Now::current();
    runner
        .state
        .control_group()
        .enabled(&[2.02, 0.0], None, now);
    runner.state.control_group().set_hold(&[0.0, 0.0]);
    runner
        .state
        .control_group()
        .submit(Command::Shutdown, now)
        .unwrap();

    runner.shutdown_step(now);

    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Moving
    );
    assert_eq!(count(&calls.release), 0);
}

#[test]
fn a_shutdown_not_requested_or_an_unpowered_arm_does_nothing() {
    let calls = Calls::default();
    let config = config("shutdown-idle");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let now = Now::current();
    assert!(!runner.shutdown_step(now));
    assert!(runner.state.powered());
    assert_eq!(count(&calls.release), 0);

    runner
        .state
        .control_group()
        .submit(Command::Shutdown, now)
        .unwrap();
    assert!(runner.shutdown_step(now));
    assert!(!runner.state.powered());
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disabled
    );
    assert_eq!(count(&calls.release), 1);
    assert_eq!(count(&calls.position_writes), 0);

    assert!(!runner.shutdown_step(now));
    assert!(!runner.state.powered());
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Disabled
    );
    assert_eq!(count(&calls.release), 1);
    assert_eq!(count(&calls.position_writes), 0);
}

#[test]
fn a_trip_clears_when_the_checks_pass_again_and_stays_while_they_fail() {
    let calls = Calls::default();
    let config = config("trip-clearing");
    let mut faulty = at([0.0, 0.0]);
    faulty.fault = Some("1: overheating".into());
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), faulty, at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    runner.state.tripped = Some(crate::limits::Trip::FeedbackFault("earlier".into()));
    let cycle = Duration::from_millis(10);
    runner.begin_cycle(cycle, None);
    assert!(
        runner.state.tripped.is_some(),
        "the fault still fails the check"
    );
    runner.begin_cycle(cycle, None);
    assert!(
        runner.state.tripped.is_none(),
        "healthy feedback clears the trip"
    );
}

#[test]
fn the_loop_answers_a_bounded_number_of_requests_each_cycle_and_the_rest_next_cycle() {
    let calls = Calls::default();
    let config = config("bounded-requests");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    let (handle, inbox) = crate::control_group_requests::control_group_channel();
    runner.inbox = inbox;
    let excess = 6;
    let answers: Vec<_> = (0..crate::control_loop::MAXIMUM_REQUESTS_PER_CYCLE + excess)
        .map(|_| handle.submit_unawaited(Command::Stop, 0, None).unwrap())
        .collect();
    let answered = |answers: &[std::sync::mpsc::Receiver<_>]| {
        answers
            .iter()
            .filter(|answer| answer.try_recv().is_ok())
            .count()
    };

    let mut clearance = crate::control_loop::GroupClearanceWorker::new();
    crate::control_loop::serve_requests(
        std::slice::from_mut(&mut runner),
        Duration::from_millis(10),
        &mut 0,
        &mut clearance,
    );
    assert_eq!(
        answered(&answers),
        crate::control_loop::MAXIMUM_REQUESTS_PER_CYCLE
    );
    crate::control_loop::serve_requests(
        std::slice::from_mut(&mut runner),
        Duration::from_millis(10),
        &mut 0,
        &mut clearance,
    );
    assert_eq!(answered(&answers), excess);
}

#[test]
fn malformed_feedback_never_becomes_a_position_or_gripper_write() {
    for positions in [
        vec![],
        vec![0.0],
        vec![f64::NAN, 0.0],
        vec![0.0, f64::INFINITY],
        vec![0.0; 3],
    ] {
        let calls = Calls::default();
        let config = config("malformed-cycle-feedback");
        let mut malformed = at([0.0, 0.0]);
        malformed.positions = positions;
        let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), at([0.0, 0.0]), malformed], &calls);
        let link = test_link(&config);
        let mut runner = powered_runner(&mut plant, &config, &link);
        assert!(matches!(
            runner.begin_cycle(Duration::from_millis(10), None),
            Begun::Pending(_)
        ));
        assert!(matches!(
            runner.begin_cycle(Duration::from_millis(10), None),
            Begun::Done(_, _)
        ));
        assert_eq!(count(&calls.position_writes), 0);
        assert_eq!(count(&calls.gripper_writes), 0);
        assert_eq!(runner.feedback.positions, vec![0.0, 0.0]);
        assert_eq!(runner.state.core.poses().unwrap().hold, vec![0.0, 0.0]);
    }
}

#[test]
fn every_enable_reading_must_have_the_control_groups_finite_joint_count() {
    for invalid_stage in 1..=3 {
        for positions in [vec![], vec![0.0], vec![f64::NAN, 0.0], vec![0.0; 3]] {
            let mut readings = vec![at([0.0, 0.0]); 4];
            readings[invalid_stage].positions = positions;
            let (refusal, calls) = enabling_error(readings, "malformed-enable-feedback");
            assert!(
                refusal.contains("finite") || refusal.contains("Expected"),
                "{refusal}"
            );
            assert_eq!(count(&calls.enable), u32::from(invalid_stage == 3));
        }
    }
}

fn start_short_move(
    runner: &mut Runner<'_, ScriptedPlant>,
    group: Option<crate::control_group::SynchronizedMoveMembership>,
) -> hebbian_contracts::CommandId {
    start_move_to(runner, group, [0.01, 0.0], 0.5)
}

fn start_move_to(
    runner: &mut Runner<'_, impl Plant>,
    group: Option<crate::control_group::SynchronizedMoveMembership>,
    target: [f64; 2],
    speed: f64,
) -> hebbian_contracts::CommandId {
    let now = Now::current();
    let plan = hebbian_contracts::CornerPlan {
        peak_speed: speed,
        trajectory_limits: None,
        segments: vec![hebbian_contracts::Segment {
            initial_gripper_angle: None,
            final_gripper_angle: None,
            pass_through: None,
            label: "target".into(),
            corners: vec![vec![0.0, 0.0], target.to_vec()],
            minimum_duration_seconds: None,
            destination_position: None,
            destination_quaternion: None,
        }],
    };
    runner
        .state
        .core
        .submit_move(
            "move",
            plan,
            hebbian_contracts::JointSpeed::new(speed).unwrap(),
            crate::control_group::ShortOfTarget::default(),
            group,
            now,
        )
        .unwrap()
        .command_id
}

fn run_motion_cycle(runner: &mut Runner<'_, ScriptedPlant>) {
    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(10), None) else {
        panic!("expected a powered control cycle");
    };
    runner.finish_cycle(pending, None);
}

#[test]
fn a_stalled_move_reports_stopped_short_and_holds_at_feedback() {
    use hebbian_contracts::CommandOutcome;

    let mut input = config("stalled-motion-hold").into_input();
    input.motion.settled_error_radians = 0.005;
    input.motion.settle_timeout_seconds = 0.2;
    let config = ControllerConfig::try_from(input).unwrap();
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let command_id = start_short_move(&mut runner, None);

    for _ in 0..100 {
        run_motion_cycle(&mut runner);
    }

    let record = runner.state.core.record(&command_id).unwrap();
    assert_eq!(record.outcome(), Some(CommandOutcome::StoppedShort));
    assert_eq!(runner.state.core.mode(), ControlGroupMode::Holding);
    assert!(
        runner
            .state
            .next_command
            .iter()
            .all(|joint| joint.abs() < 1e-6)
    );
}

#[test]
fn an_expired_trajectory_brakes_to_a_hold_before_sending_the_target() {
    use hebbian_contracts::CommandOutcome;

    let mut input = config("expired-trajectory-hold").into_input();
    input.frequency_hertz = 4.0;
    input.loop_deadline_seconds = 0.5;
    input.motion.settle_dwell_seconds = 0.02;
    input.motion.settle_timeout_seconds = 0.05;
    let config = ControllerConfig::try_from(input).unwrap();
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let command_id = start_short_move(&mut runner, None);
    run_motion_cycle(&mut runner);
    run_motion_cycle(&mut runner);
    assert_eq!(runner.state.core.mode(), ControlGroupMode::Moving);
    assert!(runner.state.next_command[0] > 0.0);

    // WHY: The delayed cycle exceeds the move's budget while staying within the loop deadline.
    let Begun::Pending(delayed_cycle) = runner.begin_cycle(Duration::from_millis(490), None) else {
        panic!("expected a powered control cycle");
    };
    runner.finish_cycle(delayed_cycle, None);

    let record = runner.state.core.record(&command_id).unwrap();
    assert_eq!(record.outcome(), Some(CommandOutcome::TimedOut));
    assert_eq!(runner.state.core.mode(), ControlGroupMode::Holding);
    assert!((0.0..0.005).contains(&runner.state.next_command[0]));
    for _ in 0..50 {
        run_motion_cycle(&mut runner);
        assert!((0.0..0.005).contains(&runner.state.next_command[0]));
    }
    let held_position = runner.state.next_command[0];
    run_motion_cycle(&mut runner);
    assert!((runner.state.next_command[0] - held_position).abs() < 1e-6);
}

#[test]
fn the_completion_and_checkpoint_wait_for_the_confirming_plant_write() {
    use hebbian_contracts::CommandOutcome;

    let config = config("confirm-motion-write");
    let completing_cycle = {
        let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
        let link = test_link(&config);
        let mut runner = powered_runner(&mut plant, &config, &link);
        let command_id = start_short_move(&mut runner, None);
        (1..100)
            .find(|_| {
                run_motion_cycle(&mut runner);
                runner.state.core.record(&command_id).unwrap().outcome()
                    == Some(CommandOutcome::Completed)
            })
            .unwrap()
    };

    for outcome in [CommandOutcome::Completed, CommandOutcome::Stopped] {
        let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
        let link = test_link(&config);
        let mut runner = powered_runner(&mut plant, &config, &link);
        let command_id = start_short_move(&mut runner, None);
        for _ in 1..completing_cycle {
            run_motion_cycle(&mut runner);
        }
        runner.plant.position_write_fails = true;
        run_motion_cycle(&mut runner);
        let record = runner.state.core.record(&command_id).unwrap();
        assert!(record.is_pending(), "{record:?}");
        assert!(record.checkpoints.is_empty(), "{record:?}");

        if outcome == CommandOutcome::Stopped {
            runner
                .state
                .core
                .submit(Command::Stop, Now::current())
                .unwrap();
        }
        runner.plant.position_write_fails = false;
        run_motion_cycle(&mut runner);
        let record = runner.state.core.record(&command_id).unwrap();
        assert_eq!(record.outcome(), Some(outcome));
        assert_eq!(record.checkpoints.len(), 1);
    }
}

#[test]
fn a_stop_with_unconfirmed_writes_ends_as_interrupted_on_bus_loss() {
    let config = config("unconfirmed-motion-stop");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let command_id = start_short_move(&mut runner, None);
    run_motion_cycle(&mut runner);
    runner
        .state
        .core
        .submit(Command::Stop, Now::current())
        .unwrap();
    runner.plant.position_write_fails = true;
    for _ in 0..50 {
        run_motion_cycle(&mut runner);
    }
    let record = runner.state.core.record(&command_id).unwrap();
    assert_eq!(
        record.outcome(),
        Some(hebbian_contracts::CommandOutcome::Interrupted)
    );
}

#[test]
fn a_stream_reports_stopped_only_after_its_braking_write_succeeds() {
    let config = config("confirm-stream-stop");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let command_id = runner
        .state
        .core
        .submit(
            Command::StartLiveMotion {
                target: hebbian_contracts::LiveTarget::Joints {
                    gripper_angle: None,
                    positions: vec![0.3, 0.0],
                },
                joint_speed: None,
            },
            Now::current(),
        )
        .unwrap()
        .command_id;
    run_motion_cycle(&mut runner);
    runner
        .state
        .core
        .submit(Command::Stop, Now::current())
        .unwrap();

    runner.plant.position_write_fails = true;
    run_motion_cycle(&mut runner);
    assert!(runner.state.core.record(&command_id).unwrap().is_pending());

    runner.plant.position_write_fails = false;
    run_motion_cycle(&mut runner);
    assert_eq!(
        runner.state.core.record(&command_id).unwrap().outcome(),
        Some(hebbian_contracts::CommandOutcome::Stopped)
    );
}

fn run_group_cycle<P: Plant>(
    runners: &mut [Runner<'_, P>],
    groups: &mut Vec<ActiveGroup>,
    before_write: impl FnOnce(&mut [Runner<'_, P>], &ActiveGroup),
) {
    let begun: Vec<_> = runners
        .iter_mut()
        .map(|runner| {
            let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(10), None)
            else {
                panic!("expected a powered group cycle");
            };
            Some(pending)
        })
        .collect();
    form_groups(runners, groups);
    let mut steps = Vec::new();
    step_groups(runners, groups, &begun, &mut steps, &mut Vec::new());
    before_write(runners, &groups[0]);
    let mut writes = begun
        .into_iter()
        .zip(&mut *runners)
        .zip(&steps)
        .map(|((pending, runner), step)| {
            let share = step.as_ref().map(|step| {
                step.as_ref()
                    .map(|index| groups[index.group].member_reference(index.member))
            });
            runner.finish_cycle(pending.unwrap(), share).group_write
        })
        .collect::<Vec<_>>();
    confirm_group_writes(runners, groups, &mut writes);
}

#[test]
fn a_lagging_member_can_slow_the_entire_group_without_raising_tracking_limits() {
    use crate::control_group::SynchronizedMoveMembership;
    use crate::control_loop::TrajectoryTracking;
    use crate::plant::NoPhysicsStandIn;
    use hebbian_contracts::CommandOutcome;

    let mut input = config("group-lag").into_input();
    input.tracking_following_lag_seconds = 0.11;
    input.tracking_static_margin_radians = 0.1;
    input.motion.acceleration_limit = 5.0;
    input.motion.jerk_limit = 20.0;
    let config = ControllerConfig::try_from(input).unwrap();
    let run = |tracking, lag| {
        let mut plants = [
            NoPhysicsStandIn::at(vec![0.0; 2], 0.02),
            NoPhysicsStandIn::at(vec![0.0; 2], lag),
        ];
        let links = [test_link(&config), test_link(&config)];
        let membership = SynchronizedMoveMembership {
            id: "lag".into(),
            control_groups: vec!["fast".into(), "slow".into()],
        };
        let mut runners: Vec<_> = plants
            .iter_mut()
            .zip(&links)
            .zip([("fast", TrajectoryTracking::Unadjusted), ("slow", tracking)])
            .map(|((plant, link), (name, pacing))| {
                let Ok(mut runner) = runner_for(
                    name,
                    plant,
                    &mut link.endpoint.borrow_mut(),
                    &config,
                    None,
                    pacing,
                ) else {
                    panic!("the runner starts");
                };
                runner.state.power_up(&[0.0; 2], None);
                runner.state.core.enabled(&[0.0; 2], None, Now::current());
                runner
            })
            .collect();
        let ids: Vec<_> = runners
            .iter_mut()
            .map(|runner| start_move_to(runner, Some(membership.clone()), [1.8, 0.5], 2.0))
            .collect();
        let mut groups = Vec::new();
        for cycle in 0..600 {
            run_group_cycle(&mut runners, &mut groups, |_, group| {
                assert_eq!(
                    group.member_reference(0).reference.positions,
                    group.member_reference(1).reference.positions
                );
            });
            if let Some(trip) = &runners[1].state.tripped {
                assert!(
                    matches!(trip, crate::limits::Trip::Tracking { .. }),
                    "{trip}"
                );
                return None;
            }
            if runners[1]
                .state
                .core
                .record(&ids[1])
                .unwrap()
                .outcome()
                .is_some()
            {
                for (runner, id) in runners.iter().zip(&ids) {
                    assert_eq!(
                        runner.state.core.record(id).unwrap().outcome(),
                        Some(CommandOutcome::Completed)
                    );
                }
                return Some(cycle);
            }
        }
        panic!("the synchronized trajectory did not finish");
    };
    assert!(run(TrajectoryTracking::Unadjusted, 0.18).is_none());
    assert!(run(TrajectoryTracking::SlowOnLag, 0.18).is_some());
    assert_eq!(
        run(TrajectoryTracking::SlowOnLag, 0.02),
        run(TrajectoryTracking::Unadjusted, 0.02)
    );
}

#[test]
fn a_partial_group_write_stops_the_group_without_publishing_completion() {
    use crate::control_group::SynchronizedMoveMembership;
    use crate::corner_path::MotionEnd;
    use hebbian_contracts::CommandOutcome;

    let mut left_input = gripper_config("confirm-group-write-left").into_input();
    left_input.tracking_static_margin_radians = 0.000_01;
    let left_config = ControllerConfig::try_from(left_input).unwrap();
    let right_config = config("confirm-group-write-right");
    let left_link = test_link(&left_config);
    let right_link = test_link(&right_config);
    let mut initial = at([0.0, 0.0]);
    initial.gripper_angle = Some(0.0);
    let mut left_plant = ScriptedPlant::new(vec![initial], &Calls::default());
    let mut right_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
    let mut runners = vec![
        powered_runner(&mut left_plant, &left_config, &left_link),
        powered_runner(&mut right_plant, &right_config, &right_link),
    ];
    runners[0].name = "left".into();
    runners[1].name = "right".into();
    let membership = SynchronizedMoveMembership {
        id: "formation".into(),
        control_groups: vec!["left".into(), "right".into()],
    };
    let command_ids: Vec<_> = runners
        .iter_mut()
        .map(|runner| start_short_move(runner, Some(membership.clone())))
        .collect();
    // WHY: The jaw settles after the short trajectory. Neither arm may announce
    // its final checkpoint before this receipt and the last group write.
    let jaw = runners[0].state.core.apply_gripper(
        crate::control_group::GripperTarget {
            angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
            speed: hebbian_contracts::JointSpeed::new(0.1).unwrap(),
        },
        Some(command_ids[0].clone()),
        Now::current(),
    );
    let mut groups = Vec::new();
    let mut write_failed = false;
    for _ in 0..100 {
        let mut fail_write = false;
        run_group_cycle(&mut runners, &mut groups, |runners, group| {
            fail_write =
                !write_failed && group.member_reference(0).progress.end == Some(MotionEnd::Reached);
            if fail_write {
                let receipt = runners[0].state.core.record(&jaw.command_id).unwrap();
                assert_eq!(receipt.outcome(), Some(CommandOutcome::Completed));
            }
            runners[1].plant.position_write_fails = fail_write;
        });
        let left = &mut runners[0];
        left.plant
            .last
            .positions
            .clone_from(&left.state.previous_command);
        let mut stopped = true;
        for (runner, command_id) in runners.iter().zip(&command_ids) {
            let record = runner.state.core.record(command_id).unwrap();
            assert!(record.checkpoints.is_empty(), "{record:?}");
            if record.is_pending() {
                stopped = false;
            } else {
                assert_eq!(record.outcome(), Some(CommandOutcome::Stopped));
            }
        }
        if stopped {
            assert!(write_failed);
            return;
        }
        write_failed |= fail_write;
    }
    panic!("the group did not stop after a partial write");
}

#[test]
fn inconsistent_group_configuration_fails_all_members_instead_of_waiting_forever() {
    use crate::control_group::{ShortOfTarget, SynchronizedMoveMembership};
    use hebbian_contracts::{CommandOutcome, CornerPlan, Segment};
    let left_config = config("group-formation-left");
    let right_config = config("group-formation-right");
    let mut mismatched_input = right_config.clone().into_input();
    mismatched_input.joint_count = 3;
    mismatched_input.driven_joints.push("third".into());
    mismatched_input.lower_limits.push(-2.0);
    mismatched_input.upper_limits.push(2.0);
    mismatched_input.joint_effort_limits.push(10.0);
    let mismatched_config = ControllerConfig::try_from(mismatched_input).unwrap();
    let mut left_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
    let mut right_plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &Calls::default());
    let left_link = test_link(&left_config);
    let right_link = test_link(&right_config);
    let mut left = powered_runner(&mut left_plant, &left_config, &left_link);
    let mut right = powered_runner(&mut right_plant, &right_config, &right_link);
    left.name = "left".into();
    right.name = "right".into();
    let membership = SynchronizedMoveMembership {
        id: "formation".into(),
        control_groups: vec!["left".into(), "right".into()],
    };
    let motion = || CornerPlan {
        peak_speed: 0.5,
        trajectory_limits: None,
        segments: vec![Segment {
            initial_gripper_angle: None,
            final_gripper_angle: None,
            pass_through: None,
            label: "target".into(),
            corners: vec![vec![0.0, 0.0], vec![0.2, 0.0]],
            minimum_duration_seconds: None,
            destination_position: None,
            destination_quaternion: None,
        }],
    };
    let now = Now::current();
    let mut ids = Vec::new();
    for runner in [&mut left, &mut right] {
        ids.push(
            runner
                .state
                .core
                .submit_move(
                    "group",
                    motion(),
                    hebbian_contracts::JointSpeed::new(0.5).unwrap(),
                    ShortOfTarget::default(),
                    Some(membership.clone()),
                    now,
                )
                .unwrap()
                .command_id,
        );
        runner.dispatch_next_command(now, None);
    }
    right.config = &mismatched_config;
    let mut runners = vec![left, right];
    let mut groups = Vec::new();
    crate::control_loop::group::form_groups(&mut runners, &mut groups);
    assert!(groups.is_empty());
    for (runner, id) in runners.iter().zip(ids) {
        let record = runner.state.core.record(&id).unwrap();
        assert_eq!(record.outcome(), Some(CommandOutcome::Failed));
        assert!(record.detail().unwrap().contains("grouped motion"));
        assert!(matches!(runner.state.activity, super::Activity::Idle));
    }
}

fn gripper_config(test_name: &str) -> ControllerConfig {
    let mut input = config(test_name).into_input();
    input.driven_joints.push("jaw".into());
    input.gripper = Some(crate::config::GripperLimits {
        closed_radians: 0.0,
        open_radians: 1.0,
        position_tolerance_radians: 0.02,
        contact_dwell_seconds: 0.2,
    });
    ControllerConfig::try_from(input).unwrap()
}

#[test]
fn startup_refuses_missing_required_gripper_feedback() {
    let calls = Calls::default();
    let config = gripper_config("missing-startup-gripper-feedback");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let Err(report) = runner_for(
        "arm",
        &mut plant,
        &mut link.endpoint.borrow_mut(),
        &config,
        Some(std::path::Path::new(&config.trace_directory)),
        super::super::TrajectoryTracking::default(),
    ) else {
        panic!("Startup must require a valid sample");
    };
    assert!(
        report
            .trip
            .is_some_and(|detail| detail.contains("Missing feedback for the configured gripper"))
    );
    assert_eq!(count(&calls.position_writes), 0);
    assert_eq!(count(&calls.gripper_writes), 0);

    let mut feedback = at([0.0, 0.0]);
    feedback.gripper_angle = Some(0.0);
    let mut recovered_plant = ScriptedPlant::new(vec![feedback], &calls);
    let recovered = runner_for(
        "arm",
        &mut recovered_plant,
        &mut link.endpoint.borrow_mut(),
        &config,
        Some(std::path::Path::new(&config.trace_directory)),
        super::super::TrajectoryTracking::default(),
    );
    assert!(recovered.is_ok(), "corrected feedback must permit a retry");
}

#[test]
fn missing_required_gripper_feedback_skips_all_motor_writes() {
    let calls = Calls::default();
    let config = gripper_config("missing-gripper-feedback");
    let mut initial = at([0.0, 0.0]);
    initial.gripper_angle = Some(0.0);
    let mut plant = ScriptedPlant::new(vec![initial, at([0.0, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.state.power_up(&[0.0, 0.0], Some(0.0));
    runner.state.core.enabled(&[0.0, 0.0], None, Now::current());
    assert!(matches!(
        runner.begin_cycle(Duration::from_millis(10), None),
        Begun::Done(_, _)
    ));
    assert_eq!(count(&calls.position_writes), 0);
    assert_eq!(count(&calls.gripper_writes), 0);
}

#[test]
fn a_missing_gripper_controller_fails_its_command_and_holds_without_reconnecting() {
    use hebbian_contracts::CommandOutcome;
    let calls = Calls::default();
    let config = gripper_config("missing-gripper-controller");
    let mut initial = at([0.0, 0.0]);
    initial.gripper_angle = Some(0.0);
    let mut plant = ScriptedPlant::new(vec![initial], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.state.power_up(&[0.0, 0.0], Some(0.0));
    runner.state.core.enabled(&[0.0, 0.0], None, Now::current());
    let record = runner
        .state
        .core
        .submit(
            Command::SetGripper {
                angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
                joint_speed: None,
            },
            Now::current(),
        )
        .unwrap();
    runner.state.gripper = None;
    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(10), None) else {
        panic!("Trusted feedback permits an explicit measured hold");
    };
    runner.finish_cycle(pending, None);
    let finished = runner.state.core.record(&record.command_id).unwrap();
    assert_eq!(finished.outcome(), Some(CommandOutcome::Failed));
    assert!(
        finished
            .detail()
            .unwrap()
            .contains("Missing measurement or controller")
    );
    assert!(runner.state.tripped.is_some());
    assert!(matches!(runner.recovery, BusRecovery::Disabled));
    assert_eq!(runner.failed_cycles, 0);
    assert_eq!(runner.state.previous_command, vec![0.0, 0.0]);
    assert_eq!(count(&calls.gripper_writes), 1);
}

#[test]
fn a_feedback_trip_blocks_the_pending_jaw_write_in_the_same_cycle() {
    use hebbian_contracts::CommandOutcome;

    let calls = Calls::default();
    let config = gripper_config("trip-before-jaw-write");
    let mut initial = at([0.0, 0.0]);
    initial.gripper_angle = Some(0.0);
    let mut plant = ScriptedPlant::new(vec![initial], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.state.power_up(&[0.0, 0.0], Some(0.0));
    runner.state.core.enabled(&[0.0, 0.0], None, Now::current());
    let gripper = runner
        .state
        .core
        .submit(
            Command::SetGripper {
                angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
                joint_speed: None,
            },
            Now::current(),
        )
        .unwrap();
    runner.plant.last.fault = Some("Overvoltage".into());

    run_motion_cycle(&mut runner);

    assert_eq!(count(&calls.gripper_writes), 0);
    assert_eq!(count(&calls.position_writes), 1);
    let record = runner.state.core.record(&gripper.command_id).unwrap();
    assert_eq!(record.outcome(), Some(CommandOutcome::Failed));
    assert!(record.detail().unwrap().contains("Overvoltage"));
}

fn policy_tracking_config(test_name: &str) -> ControllerConfig {
    let mut input = config(test_name).into_input();
    input.tracking_static_margin_radians = 0.1;
    input.tracking_following_lag_seconds = 0.11;
    input.max_joint_speed = 2.5;
    input.motion.acceleration_limit = 5.0;
    input.motion.jerk_limit = 80.0;
    ControllerConfig::try_from(input).unwrap()
}

fn delayed_braking_feedback(cycles: usize) -> Vec<Feedback> {
    let dt = 0.02;
    let mut pos = 0.0;
    let mut vel = 2.0;
    let mut readings = Vec::with_capacity(cycles);
    for cycle in 0..cycles {
        let mut fb = at([pos, 0.0]);
        fb.velocities = vec![vel, 0.0];
        readings.push(fb);
        if cycle >= 4 {
            vel = (vel - 5.0 * dt).max(0.0);
        }
        pos += vel * dt;
    }
    readings
}

#[test]
fn stopping_a_moving_policy_reach_brakes_smoothly_under_servo_delay() {
    use crate::control_group::ReachGoal;
    use crate::control_loop::activity::Activity;
    use crate::policy::ActiveReach;
    use hebbian_contracts::CommandOutcome;
    use nalgebra::Isometry3;

    let calls = Calls::default();
    let config = policy_tracking_config("policy-stop-delayed-braking");
    let mut readings = vec![at([0.0, 0.0])];
    readings.extend(delayed_braking_feedback(25));
    let mut plant = ScriptedPlant::new(readings, &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let command_id = start_short_move(&mut runner, None);
    run_motion_cycle(&mut runner);

    let policy_cfg = crate::policy::test_policy_config("so101_pose_v1");
    runner.state.activity = Activity::Reach(Box::new(ActiveReach::new(
        ReachGoal {
            target: Isometry3::identity(),
            position_tolerance_meters: 0.02,
            orientation_tolerance_radians: 0.1,
        },
        &policy_cfg,
    )));
    runner.state.previous_command = vec![0.25, 0.0];
    runner.state.policy_command_issued = true;
    runner.state.policy_issued_speeds = vec![2.0, 0.0];
    runner.state.filter.reset(&[0.25, 0.0]);

    runner
        .state
        .core
        .submit(Command::Stop, Now::current())
        .unwrap();
    assert!(runner.state.core.stop_requested());

    for cycle in 0..25 {
        run_motion_cycle(&mut runner);
        assert!(
            runner.state.tripped.is_none(),
            "unexpected trip on braking cycle {cycle}: {:?}",
            runner.state.tripped
        );
    }
    assert!(!runner.state.policy_command_issued);
    assert_eq!(
        runner.state.core.record(&command_id).unwrap().outcome(),
        Some(CommandOutcome::Stopped)
    );
    assert!(runner.state.previous_command[0] > 0.25);
}

#[test]
fn stopping_a_policy_stream_brakes_smoothly_under_servo_delay() {
    use crate::control_loop::activity::{Activity, PolicySession};
    use hebbian_contracts::CommandOutcome;

    let calls = Calls::default();
    let config = policy_tracking_config("policy-stream-stop-delayed-braking");
    let mut readings = vec![at([0.0, 0.0])];
    readings.extend(delayed_braking_feedback(25));
    let mut plant = ScriptedPlant::new(readings, &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let command_id = runner
        .state
        .core
        .submit(
            Command::StartLiveMotion {
                target: hebbian_contracts::LiveTarget::Joints {
                    gripper_angle: None,
                    positions: vec![0.0, 0.0],
                },
                joint_speed: None,
            },
            Now::current(),
        )
        .unwrap()
        .command_id;
    run_motion_cycle(&mut runner);
    let Activity::Stream(stream) = &mut runner.state.activity else {
        panic!("expected active stream");
    };
    stream.policy_session = PolicySession::Continue;
    runner.state.previous_command = vec![0.25, 0.0];
    runner.state.policy_command_issued = true;
    runner.state.policy_issued_speeds = vec![2.0, 0.0];
    runner.state.filter.reset(&[0.25, 0.0]);

    runner
        .state
        .core
        .submit(Command::Stop, Now::current())
        .unwrap();
    for cycle in 0..25 {
        run_motion_cycle(&mut runner);
        assert!(
            runner.state.tripped.is_none(),
            "unexpected trip on stream braking cycle {cycle}: {:?}",
            runner.state.tripped
        );
    }
    assert!(!runner.state.policy_command_issued);
    assert_eq!(
        runner.state.core.record(&command_id).unwrap().outcome(),
        Some(CommandOutcome::Stopped)
    );
}

#[test]
fn measured_hold_after_policy_commits_zero_commanded_velocity() {
    let calls = Calls::default();
    let config = policy_tracking_config("policy-measured-hold-zero-velocity");
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), at([0.15, 0.0])], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.state.power_up(&[0.0, 0.0], None);
    runner.state.core.enabled(&[0.0, 0.0], None, Now::current());

    runner.state.previous_command = vec![0.25, 0.0];
    runner.state.policy_command_issued = true;
    runner.state.policy_issued_speeds = vec![2.0, 0.0];
    runner.state.filter.reset(&[0.0, 0.0]);
    runner.state.hold_at = Some(vec![0.0, 0.0]);

    run_motion_cycle(&mut runner);
    assert!(runner.state.tripped.is_none());
    assert_eq!(runner.state.previous_command, vec![0.0, 0.0]);
    assert_eq!(runner.state.commanded_velocities, vec![0.0, 0.0]);
    assert!(!runner.state.policy_command_issued);

    run_motion_cycle(&mut runner);
    assert!(
        matches!(
            runner.state.tripped,
            Some(crate::limits::Trip::Tracking { .. })
        ),
        "expected Tracking trip on 0.15 rad deviation from rest hold, got {:?}",
        runner.state.tripped
    );
}

#[test]
fn policy_stall_charges_committed_command_elapsed_time_across_slow_and_failed_cycles() {
    use crate::control_loop::activity::PolicyStallLimit;

    let calls = Calls::default();
    let config = policy_tracking_config("policy-stall-committed-elapsed");
    let blocked = at([0.0, 0.0]);
    let mut plant = ScriptedPlant::new(
        vec![
            blocked.clone(),
            blocked.clone(),
            blocked.clone(),
            blocked.clone(),
        ],
        &calls,
    );
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.state.policy_stall_limit = Some(PolicyStallLimit {
        stall_seconds: 0.25,
        settled_speed: 0.15,
    });
    runner.state.power_up(&[0.0, 0.0], None);
    runner.state.core.enabled(&[0.0, 0.0], None, Now::current());

    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(180), None) else {
        panic!("expected pending cycle");
    };
    runner.finish_cycle(pending, None);
    assert_eq!(runner.state.policy_stalled_seconds, vec![0.0, 0.0]);
    assert!(runner.state.tripped.is_none());

    runner.state.previous_command = vec![0.1, 0.0];
    runner.state.policy_command_issued = true;
    runner.state.policy_issued_speeds = vec![0.0, 0.0];
    runner.state.policy_at_full_lead = vec![true, false];

    runner.plant.position_write_fails = true;
    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(80), None) else {
        panic!("expected pending cycle");
    };
    runner.finish_cycle(pending, None);
    assert!((runner.state.policy_stalled_seconds[0] - 0.08).abs() < 1e-9);
    assert!(runner.state.policy_command_issued);
    assert!(runner.state.tripped.is_none());

    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(100), None) else {
        panic!("expected pending cycle");
    };
    runner.finish_cycle(pending, None);
    assert!((runner.state.policy_stalled_seconds[0] - 0.18).abs() < 1e-9);
    assert!(runner.state.tripped.is_none());

    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(100), None) else {
        panic!("expected pending cycle");
    };
    runner.finish_cycle(pending, None);
    assert!(
        matches!(
            runner.state.tripped,
            Some(crate::limits::Trip::Policy(ref msg)) if msg.contains("stalled")
        ),
        "expected policy stall trip after 0.28 s, got {:?}",
        runner.state.tripped
    );

    let _queued = start_short_move(&mut runner, None);
    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(20), None) else {
        panic!("expected pending cycle");
    };
    runner.finish_cycle(pending, None);
    assert!(matches!(
        runner.state.activity,
        crate::control_loop::activity::Activity::Idle
    ));

    let mut reached = at([0.1, 0.0]);
    reached.velocities = vec![0.0, 0.0];
    runner.plant.readings.push_back(reached);
    runner.plant.position_write_fails = false;
    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(20), None) else {
        panic!("expected pending cycle");
    };
    runner.finish_cycle(pending, None);
    assert_eq!(runner.state.policy_stalled_seconds, vec![0.0, 0.0]);
    assert!(!runner.state.policy_command_issued);
}

#[test]
fn failed_write_keeps_committed_policy_tracking_allowance() {
    let calls = Calls::default();
    let config = policy_tracking_config("policy-failed-write-allowance");
    let initial = at([0.0, 0.0]);
    let mut plant = ScriptedPlant::new(vec![initial.clone(), initial.clone(), initial], &calls);
    plant.position_write_fails = true;
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    runner.state.power_up(&[0.0, 0.0], None);
    runner.state.core.enabled(&[0.0, 0.0], None, Now::current());

    runner.state.previous_command = vec![0.25, 0.0];
    runner.state.policy_command_issued = true;
    runner.state.policy_issued_speeds = vec![2.0, 0.0];
    runner.state.policy_at_full_lead = vec![false, false];
    runner.state.policy_stalled_seconds = vec![0.06, 0.0];

    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(20), None) else {
        panic!("expected pending cycle");
    };
    runner.finish_cycle(pending, None);

    assert_eq!(runner.state.previous_command, vec![0.25, 0.0]);
    assert!(runner.state.policy_command_issued);
    assert_eq!(runner.state.policy_issued_speeds, vec![2.0, 0.0]);
    assert!(runner.state.tripped.is_none());

    runner.plant.position_write_fails = false;
    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(20), None) else {
        panic!("expected pending cycle");
    };
    runner.finish_cycle(pending, None);
    assert!(
        runner.state.tripped.is_none(),
        "unexpected tracking trip after failed write: {:?}",
        runner.state.tripped
    );
    assert!(!runner.state.policy_command_issued);
}

#[test]
fn enable_runs_after_unpowered_arm_moves_beyond_tracking_margin() {
    let calls = Calls::default();
    let config = config("enable-moved-unpowered");
    let moved = at([0.5, 0.0]);
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), moved.clone(), moved], &calls);
    let link = test_link(&config);
    let mut runner = runner(&mut plant, &config, &link);
    assert!(!runner.state.powered());
    assert_eq!(runner.state.previous_command, vec![0.0, 0.0]);

    let command_id = request_enable(&mut runner);
    let record = wait_for_enable(&mut runner, &command_id);
    assert_eq!(
        record.outcome(),
        Some(hebbian_contracts::CommandOutcome::Completed)
    );
    assert!(runner.state.powered());
    assert_eq!(runner.state.previous_command, vec![0.5, 0.0]);
}

#[test]
fn release_runs_while_effort_and_feedback_faults_persist() {
    let calls = Calls::default();
    let config = config("release-during-fault");
    let mut faulted = at([0.0, 0.0]);
    faulted.efforts = vec![20.0, 0.0];
    faulted.fault = Some("overheat".into());
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), faulted], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let command_id = runner
        .state
        .control_group()
        .submit(Command::Disable, Now::current())
        .unwrap()
        .command_id;

    let Begun::Done(_, restart_timer) = runner.begin_cycle(Duration::from_millis(20), None) else {
        panic!("release must power off before commanding joints");
    };
    assert!(restart_timer);
    assert!(!runner.state.powered());
    assert_eq!(count(&calls.release), 1);
    let record = runner.state.core.record(&command_id).unwrap();
    assert_eq!(
        record.outcome(),
        Some(hebbian_contracts::CommandOutcome::Completed)
    );
}

#[test]
fn shutdown_releases_without_moving_while_fault_persists() {
    let calls = Calls::default();
    let config = config("shutdown-during-fault");
    let mut faulted = at([0.5, 0.0]);
    faulted.fault = Some("voltage fault".into());
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), faulted], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    runner.state.previous_command = vec![0.5, 0.0];
    runner
        .state
        .control_group()
        .submit(Command::Shutdown, Now::current())
        .unwrap();

    let Begun::Done(_, restart_timer) = runner.begin_cycle(Duration::from_millis(20), None) else {
        panic!("shutdown under fault must release instead of commanding a return motion");
    };
    assert!(restart_timer);
    assert!(!runner.state.powered());
    assert_eq!(
        runner.state.shutdown_return,
        super::ShutdownReturn::SkippedAfterTrip
    );
    assert_eq!(count(&calls.position_writes), 0);
    assert_eq!(count(&calls.release), 1);
}

#[test]
fn enable_refuses_before_torque_on_when_feedback_reports_fault_or_effort() {
    for (name, make_feedback, expected_substring) in [
        (
            "enable-pre-torque-fault",
            {
                let mut sample = at([0.0, 0.0]);
                sample.fault = Some("voltage fault".into());
                sample
            },
            "voltage fault",
        ),
        (
            "enable-pre-torque-effort",
            {
                let mut sample = at([0.0, 0.0]);
                sample.efforts = vec![20.0, 0.0];
                sample
            },
            "effort",
        ),
    ] {
        let calls = Calls::default();
        let config = config(name);
        let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), make_feedback], &calls);
        let link = test_link(&config);
        let mut runner = runner(&mut plant, &config, &link);

        let command_id = request_enable(&mut runner);
        let Begun::Done(_, restart_timer) = runner.begin_cycle(Duration::from_millis(20), None)
        else {
            panic!("refused enable must stay unpowered");
        };
        assert!(restart_timer);
        assert!(!runner.state.powered());
        assert_eq!(
            count(&calls.enable),
            0,
            "{name} must not torque on before rejecting faulted feedback"
        );
        let record = runner.state.core.record(&command_id).unwrap();
        assert_eq!(
            record.outcome(),
            Some(hebbian_contracts::CommandOutcome::Failed)
        );
        assert!(
            record
                .detail()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains(expected_substring),
            "unexpected detail for {name}: {:?}",
            record.detail()
        );
    }
}

#[test]
fn shutdown_after_policy_stall_trip_during_motion_releases_without_returning_to_rest() {
    let calls = Calls::default();
    let config = policy_tracking_config("shutdown-after-policy-stall");
    let away = at([0.5, 0.0]);
    let mut plant = ScriptedPlant::new(
        vec![at([0.0, 0.0]), away.clone(), away.clone(), away],
        &calls,
    );
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let now = Now::current();
    let stream = runner
        .state
        .control_group()
        .submit(
            Command::StartLiveMotion {
                target: hebbian_contracts::LiveTarget::Joints {
                    positions: vec![0.5, 0.0],

                    gripper_angle: None,
                },
                joint_speed: None,
            },
            now,
        )
        .unwrap();
    runner.dispatch_next_command(now, None);
    assert!(matches!(runner.state.activity, super::Activity::Stream(_)));
    assert_eq!(
        runner.state.core.active_command_id(),
        Some(stream.command_id.as_str())
    );

    runner.state.policy_stall_limit = Some(crate::control_loop::activity::PolicyStallLimit {
        stall_seconds: 0.05,
        settled_speed: 0.05,
    });
    runner.state.previous_command = vec![0.6, 0.0];
    runner.state.policy_command_issued = true;
    runner.state.policy_issued_speeds = vec![0.0, 0.0];
    runner.state.policy_at_full_lead = vec![true, false];
    runner.state.policy_stalled_seconds = vec![0.04, 0.0];

    runner
        .state
        .control_group()
        .submit(Command::Shutdown, now)
        .unwrap();

    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(20), None) else {
        panic!("active stream cycle trips in finish_cycle before releasing");
    };
    runner.finish_cycle(pending, None);
    assert!(runner.state.tripped.is_some());
    assert_eq!(
        runner.state.shutdown_return,
        super::ShutdownReturn::SkippedAfterTrip
    );
    assert!(!runner.state.policy_command_issued);
    assert_eq!(count(&calls.release), 0);

    let writes_before_release = count(&calls.position_writes);
    let Begun::Done(flow, restart_timer) = runner.begin_cycle(Duration::from_millis(20), None)
    else {
        panic!("next cycle after stall trip under shutdown must release in place");
    };
    assert!(matches!(flow, Flow::End));
    assert!(restart_timer);
    assert!(!runner.state.powered());
    assert_eq!(
        runner.state.shutdown_return,
        super::ShutdownReturn::SkippedAfterTrip
    );
    assert_eq!(count(&calls.release), 1);
    assert_eq!(count(&calls.position_writes), writes_before_release);
}

#[test]
fn failed_shutdown_release_faults_arm_and_records_trip() {
    let calls = Calls::default();
    let config = config("shutdown-release-fails");
    let mut faulted = at([0.5, 0.0]);
    faulted.fault = Some("voltage fault".into());
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), faulted], &calls);
    plant.release_fails = true;
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    runner.state.previous_command = vec![0.5, 0.0];
    runner
        .state
        .control_group()
        .submit(Command::Shutdown, Now::current())
        .unwrap();

    let Begun::Done(flow, restart_timer) = runner.begin_cycle(Duration::from_millis(20), None)
    else {
        panic!("shutdown release failure must still exit the powered cycle");
    };
    assert!(matches!(flow, Flow::End));
    assert!(restart_timer);
    assert!(!runner.state.powered());
    assert_eq!(
        runner.state.control_group().mode(),
        ControlGroupMode::Faulted
    );
    assert!(
        runner
            .report
            .trip
            .as_deref()
            .is_some_and(|trip| trip.contains("Could not confirm torque release")),
        "expected unconfirmed torque release in report.trip, got {:?}",
        runner.report.trip
    );
}

#[test]
fn rejected_group_member_fails_waiting_peers_instead_of_stranding_them() {
    use crate::control_group::{ShortOfTarget, SynchronizedMoveMembership};
    use hebbian_contracts::{CommandOutcome, CornerPlan, Segment};

    let left_config = config("group-reject-left");
    let right_config = config("group-reject-right");
    let mut left_faulted = at([0.0, 0.0]);
    left_faulted.efforts = vec![20.0, 0.0];
    let mut left_plant = ScriptedPlant::new(vec![at([0.0, 0.0]), left_faulted], &Calls::default());
    let mut right_plant =
        ScriptedPlant::new(vec![at([0.0, 0.0]), at([0.0, 0.0])], &Calls::default());
    let left_link = test_link(&left_config);
    let right_link = test_link(&right_config);
    let mut left = powered_runner(&mut left_plant, &left_config, &left_link);
    let mut right = powered_runner(&mut right_plant, &right_config, &right_link);
    left.name = "left".into();
    right.name = "right".into();
    let membership = SynchronizedMoveMembership {
        id: "rejected-member-group".into(),
        control_groups: vec!["left".into(), "right".into()],
    };
    let motion = || CornerPlan {
        peak_speed: 0.5,
        trajectory_limits: None,
        segments: vec![Segment {
            initial_gripper_angle: None,
            final_gripper_angle: None,
            pass_through: None,
            label: "target".into(),
            corners: vec![vec![0.0, 0.0], vec![0.2, 0.0]],
            minimum_duration_seconds: None,
            destination_position: None,
            destination_quaternion: None,
        }],
    };
    let now = Now::current();
    let left_id = left
        .state
        .core
        .submit_move(
            "group",
            motion(),
            hebbian_contracts::JointSpeed::new(0.5).unwrap(),
            ShortOfTarget::default(),
            Some(membership.clone()),
            now,
        )
        .unwrap()
        .command_id;
    let right_id = right
        .state
        .core
        .submit_move(
            "group",
            motion(),
            hebbian_contracts::JointSpeed::new(0.5).unwrap(),
            ShortOfTarget::default(),
            Some(membership),
            now,
        )
        .unwrap()
        .command_id;

    let Begun::Pending(left_pending) = left.begin_cycle(Duration::from_millis(20), None) else {
        panic!("left stays powered while tripped");
    };
    let Begun::Pending(right_pending) = right.begin_cycle(Duration::from_millis(20), None) else {
        panic!("right stays powered while waiting for group");
    };

    let mut runners = vec![left, right];
    let mut groups = Vec::new();
    crate::control_loop::group::form_groups(&mut runners, &mut groups);
    assert!(groups.is_empty());

    runners[0].finish_cycle(left_pending, None);
    runners[1].finish_cycle(right_pending, None);

    let left_record = runners[0].state.core.record(&left_id).unwrap();
    assert_eq!(left_record.outcome(), Some(CommandOutcome::Failed));
    assert!(
        left_record
            .detail()
            .unwrap()
            .contains("The control group is tripped")
    );
    assert!(matches!(runners[0].state.activity, super::Activity::Idle));

    let right_record = runners[1].state.core.record(&right_id).unwrap();
    assert_eq!(right_record.outcome(), Some(CommandOutcome::Stopped));
    assert!(
        right_record.detail().unwrap().contains("left ended failed"),
        "unexpected right detail: {:?}",
        right_record.detail()
    );
    assert!(matches!(runners[1].state.activity, super::Activity::Idle));
}

#[test]
fn soft_trip_during_settling_finishes_queued_replacement_move() {
    use hebbian_contracts::{CommandOutcome, CornerPlan, Segment};

    let calls = Calls::default();
    let config = config("trip-during-settling-replacement");
    let mut faulted = at([0.2, 0.0]);
    faulted.fault = Some("voltage fault".into());
    let mut plant = ScriptedPlant::new(vec![at([0.0, 0.0]), faulted], &calls);
    let link = test_link(&config);
    let mut runner = powered_runner(&mut plant, &config, &link);
    let now = Now::current();

    let first_id = start_short_move(&mut runner, None);
    runner.dispatch_next_command(now, None);
    runner.state.core.observe(now, &[0.2, 0.0], None, None);
    runner.state.core.set_settling(true);

    let replacement = runner
        .state
        .control_group()
        .submit(
            Command::Move {
                label: "replacement".into(),
                plan: CornerPlan {
                    peak_speed: 0.5,
                    trajectory_limits: None,
                    segments: vec![Segment {
                        initial_gripper_angle: None,
                        final_gripper_angle: None,
                        pass_through: None,
                        label: "target".into(),
                        corners: vec![vec![0.2, 0.0], vec![0.4, 0.0]],
                        minimum_duration_seconds: None,
                        destination_position: None,
                        destination_quaternion: None,
                    }],
                },
                joint_speed: hebbian_contracts::JointSpeed::new(0.5).unwrap(),
                path_limited: None,
                pose_limited: None,
            },
            now,
        )
        .unwrap();

    assert_eq!(
        runner.state.core.record(&first_id).unwrap().outcome(),
        Some(CommandOutcome::Superseded)
    );
    assert_eq!(
        runner
            .state
            .core
            .record(&replacement.command_id)
            .unwrap()
            .outcome(),
        None
    );

    let Begun::Pending(pending) = runner.begin_cycle(Duration::from_millis(20), None) else {
        panic!("powered trip cycle should finish through publish_trip");
    };
    runner.finish_cycle(pending, None);

    let replacement_record = runner.state.core.record(&replacement.command_id).unwrap();
    assert_eq!(replacement_record.outcome(), Some(CommandOutcome::Stopped));
    assert!(
        replacement_record
            .detail()
            .unwrap_or("")
            .contains("voltage fault"),
        "expected trip reason in stopped replacement detail, got {:?}",
        replacement_record.detail()
    );
    assert!(runner.state.control_group().next_job().is_none());
    assert!(matches!(runner.state.activity, super::Activity::Idle));
}

#[test]
fn observation_only_plant_refuses_joint_and_gripper_writes() {
    use super::WRITE_PERMIT;
    use crate::plant::{ObservationOnlyPlant, ObservationSource};

    struct FeedbackSource;

    impl ObservationSource for FeedbackSource {
        fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
            *feedback = Feedback::default();
            Ok(())
        }
    }

    let mut plant = ObservationOnlyPlant::new(Box::new(FeedbackSource));
    assert_eq!(
        plant
            .command(&WRITE_PERMIT, &[0.2], 0.02)
            .unwrap_err()
            .to_string(),
        "This control group is observation-only"
    );
    assert_eq!(
        plant
            .command_gripper(&WRITE_PERMIT, 0.5)
            .unwrap_err()
            .to_string(),
        "This control group is observation-only"
    );
}
