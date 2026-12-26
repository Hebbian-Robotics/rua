#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "This integration-test target may abort on failed setup or unexpected outcomes."
)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::control_loop::{ControlGroupSetup, run, run_control_groups};
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_controller::plant::{Feedback, NoPhysicsStandIn, Pacing, Plant, PlantWritePermit};
use serde_json::{Value, json};

use super::support::{LinkClient, RunningControlGroups};
use hebbian_contracts::{
    Command, CommandOutcome, CommandRecord, ControlGroupMode, ControlGroupMove, CornerPlan, Event,
    Sample, Segment,
};
use hebbian_rua_controller::controller_transport::{ControllerAnswer, ControllerRequest};

const CONFIG: &str = include_str!("../support/two_joint_config.json");

fn control() -> Arc<MotionAuthority> {
    Arc::new(MotionAuthority::new())
}

fn test_config() -> ControllerConfig {
    let mut config = ControllerConfig::parse(CONFIG).unwrap().into_input();
    config.trace_directory = std::env::temp_dir()
        .join("hebbian-rua-server-test-traces")
        .to_string_lossy()
        .into_owned();
    ControllerConfig::try_from(config).unwrap()
}

fn in_mode(mode: ControlGroupMode) -> impl FnMut(&Event) -> bool {
    move |event| matches!(event, Event::State(sample) if sample.mode == mode)
}

#[test]
fn the_loop_runs_until_shutdown_is_requested() {
    let config = test_config();
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let loop_shutdown_requested = Arc::clone(&shutdown_requested);
    let (link, link_endpoint) = Link::new(&config, control()).unwrap();
    let mut link_endpoint = Some(link_endpoint);
    let mut client = LinkClient::connect(&link.handle());
    let loop_thread = std::thread::spawn(move || {
        let mut plant = NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02);
        let report = run(
            &mut plant,
            &mut link_endpoint,
            &config,
            None,
            &loop_shutdown_requested,
        );
        link.close();
        report
    });
    client.read_until(in_mode(ControlGroupMode::Disabled));
    assert!(!loop_thread.is_finished(), "the loop awaits shutdown");
    shutdown_requested.store(true, Ordering::Relaxed);
    let report = loop_thread.join().unwrap();
    assert!(report.trip.is_none());
}

#[test]
fn a_simulated_arm_recovers_from_just_outside_a_joint_limit() {
    let config = test_config();
    let (link, link_endpoint) = Link::new(&config, control()).unwrap();
    let mut link_endpoint = Some(link_endpoint);
    let handle = link.handle();
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let loop_shutdown_requested = Arc::clone(&shutdown_requested);
    let loop_thread = std::thread::spawn(move || {
        let mut plant = NoPhysicsStandIn::at(vec![2.02, 0.0], 0.02);
        let report = run(
            &mut plant,
            &mut link_endpoint,
            &config,
            Some(Duration::from_secs(4)),
            &loop_shutdown_requested,
        );
        link.close();
        report
    });
    let mut client = LinkClient::connect(&handle);
    client.command(Command::Enable);
    client.read_until(in_mode(ControlGroupMode::Holding));
    let accepted = client.command(Command::Move {
        label: "recover".into(),
        plan: straight_plan("recover", [2.02, 0.0], [1.8, 0.0]),
        joint_speed: hebbian_contracts::JointSpeed::new(1.0).unwrap(),
        path_limited: None,
        pose_limited: None,
    });
    let outcome = client.read_until(|event| {
        matches!(event, Event::Record(record) if record.command_id == accepted.command_id && record.outcome().is_some())
    });
    assert!(
        matches!(outcome, Event::Record(ref record) if record.outcome() == Some(CommandOutcome::Completed)),
        "{outcome:?}"
    );
    shutdown_requested.store(true, Ordering::Relaxed);
    assert!(loop_thread.join().unwrap().trip.is_none());
}

struct TwoControlGroups {
    left: LinkClient,
    right: LinkClient,
    faults: [Arc<AtomicBool>; 2],
    _running_control_groups: RunningControlGroups,
}

struct SwitchedFaultPlant {
    inner: NoPhysicsStandIn,
    fault: Arc<AtomicBool>,
}

impl Plant for SwitchedFaultPlant {
    fn pacing(&self) -> Pacing {
        self.inner.pacing()
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        self.inner.read_feedback_into(feedback)?;
        if self.fault.load(Ordering::Relaxed) {
            feedback.fault = Some("overheating".to_owned());
        }
        Ok(())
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

    fn release(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.inner.release(permit)
    }
}

fn two_control_groups() -> TwoControlGroups {
    let faults = [
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    ];
    let control = control();
    let setups: Vec<(ControlGroupSetup<SwitchedFaultPlant>, Link)> = ["left", "right"]
        .iter()
        .zip(&faults)
        .map(|(name, fault)| {
            let mut config = test_config().into_input();
            config.urdf =
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/two_joint.urdf").into();
            config.base_pose = Some(hebbian_contracts::BasePose {
                position_meters: [0.0, if *name == "right" { 1.0 } else { 0.0 }, 0.0],
                yaw_radians: 0.0,
            });
            config.self_collision = Some(hebbian_contracts::SelfCollisionConfig {
                penetration_tolerance_meters: 0.003,
                allowed_collision_pairs: Vec::new(),
            });
            let config = ControllerConfig::try_from(config).unwrap();
            let (link, link_endpoint) = Link::new(&config, Arc::clone(&control)).unwrap();
            let mut link_endpoint = Some(link_endpoint);
            (
                ControlGroupSetup::new(
                    (*name).to_owned(),
                    config,
                    SwitchedFaultPlant {
                        inner: NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
                        fault: Arc::clone(fault),
                    },
                    link_endpoint.take().unwrap(),
                ),
                link,
            )
        })
        .collect();
    let handles: Vec<_> = setups.iter().map(|(_, link)| link.handle()).collect();
    let running_control_groups = RunningControlGroups::start(setups);
    let mut left = LinkClient::connect(&handles[0]);
    let mut right = LinkClient::connect(&handles[1]);
    for client in [&mut left, &mut right] {
        client.command(Command::Enable);
        client.read_until(in_mode(ControlGroupMode::Holding));
    }
    TwoControlGroups {
        left,
        right,
        faults,
        _running_control_groups: running_control_groups,
    }
}

fn straight_plan(label: &str, start: [f64; 2], target: [f64; 2]) -> CornerPlan {
    CornerPlan {
        peak_speed: 1.0,
        trajectory_limits: None,
        segments: vec![Segment {
            initial_gripper_angle: None,
            final_gripper_angle: None,
            pass_through: None,
            label: label.into(),
            corners: vec![start.to_vec(), target.to_vec()],
            minimum_duration_seconds: None,
            destination_position: None,
            destination_quaternion: None,
        }],
    }
}

fn move_control_groups(client: &LinkClient, targets: [[f64; 2]; 2]) -> Vec<CommandRecord> {
    let moves = ["left", "right"]
        .into_iter()
        .zip(targets)
        .map(|(control_group, target)| ControlGroupMove {
            control_group: control_group.into(),
            plan: straight_plan("group_target", [0.0, 0.0], target),
            joint_speed: hebbian_contracts::JointSpeed::new(1.0).unwrap(),
            path_limited: None,
            pose_limited: None,
        })
        .map(|part| {
            hebbian_rua_controller::action_step::PreparedControlGroupAction::from_group_move(
                "move_control_groups",
                part,
            )
        })
        .collect();
    match client.submit(ControllerRequest::ActionStep {
        fencing_tokens: [("left".into(), 0), ("right".into(), 0)]
            .into_iter()
            .collect(),
        actions: moves,
        trace_context: None,
    }) {
        ControllerAnswer::ActionStep(records) => {
            records.into_iter().map(|entry| entry.record).collect()
        }
        answer @ (ControllerAnswer::ControlHandoffReadiness(_)
        | ControllerAnswer::CancelledCommand
        | ControllerAnswer::Submitted(_)
        | ControllerAnswer::Refused { .. }) => panic!("group move was not accepted: {answer:?}"),
    }
}

fn ended_record(client: &mut LinkClient) -> hebbian_contracts::CommandRecord {
    let Event::Record(record) = client.read_until(
        |event| matches!(event, Event::Record(record) if record.label == "move_control_groups" && record.outcome().is_some()),
    ) else {
        unreachable!()
    };
    record
}

#[test]
fn a_grouped_move_takes_every_arm_to_its_target() {
    let mut control_groups = two_control_groups();
    let records = move_control_groups(&control_groups.left, [[0.6, 0.0], [0.0, -0.3]]);
    assert_eq!(records.len(), 2);
    assert!(records[0].synchronized_move_id().is_some());
    assert_eq!(
        records[0].synchronized_move_id(),
        records[1].synchronized_move_id()
    );

    let left = ended_record(&mut control_groups.left);
    let right = ended_record(&mut control_groups.right);
    assert_eq!(left.outcome(), Some(CommandOutcome::Completed), "{left:?}");
    assert_eq!(
        right.outcome(),
        Some(CommandOutcome::Completed),
        "{right:?}"
    );
    let joints_error = |record: &hebbian_contracts::CommandRecord| {
        record
            .achieved()
            .and_then(|achieved| achieved.joint_error_radians)
            .unwrap()
    };
    assert!(joints_error(&left) < 0.1 && joints_error(&right) < 0.1);
}

#[test]
fn when_one_arm_of_a_group_ends_early_the_others_stop_and_hold() {
    let mut control_groups = two_control_groups();
    move_control_groups(&control_groups.left, [[1.5, 0.0], [0.0, 1.5]]);
    control_groups
        .right
        .read_until(in_mode(ControlGroupMode::Moving));
    control_groups.left.command(Command::Stop);
    let left = ended_record(&mut control_groups.left);
    let right = ended_record(&mut control_groups.right);
    assert_eq!(left.outcome(), Some(CommandOutcome::Stopped));
    assert_eq!(right.outcome(), Some(CommandOutcome::Stopped), "{right:?}");
    assert!(
        right
            .detail()
            .is_some_and(|detail| detail.contains("left requested stop")),
        "{right:?}"
    );
    control_groups
        .right
        .read_until(in_mode(ControlGroupMode::Holding));
}

#[test]
fn a_trip_on_one_arm_of_a_group_stops_the_other() {
    let mut control_groups = two_control_groups();
    move_control_groups(&control_groups.left, [[1.5, 0.0], [0.0, 1.5]]);
    control_groups
        .right
        .read_until(in_mode(ControlGroupMode::Moving));
    control_groups.faults[0].store(true, Ordering::Relaxed);
    let left = ended_record(&mut control_groups.left);
    let right = ended_record(&mut control_groups.right);
    assert_eq!(left.outcome(), Some(CommandOutcome::Tripped), "{left:?}");
    assert_eq!(right.outcome(), Some(CommandOutcome::Stopped), "{right:?}");
    assert!(
        right
            .detail()
            .is_some_and(|detail| detail.contains("left ended tripped")),
        "{right:?}"
    );
}

fn fake_simulator(
    directory: &Path,
    answer_steps: usize,
) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let directory = directory.to_path_buf();
    let (shutdown_sender, shutdown_receiver) = std::sync::mpsc::channel();
    let simulator_thread = std::thread::spawn(move || {
        let names = ["left", "right"];
        let mut streams = Vec::new();
        for name in names {
            let path = directory.join(format!("{name}.plant.sock"));
            let deadline = Instant::now() + Duration::from_secs(5);
            let stream = loop {
                if let Ok(stream) = UnixStream::connect(&path) {
                    break stream;
                }
                assert!(Instant::now() < deadline, "no plant socket for {name}");
                std::thread::sleep(Duration::from_millis(10));
            };
            let mut writer = stream.try_clone().unwrap();
            let hello = json!({
                "protocol_version": 1, "joint_names": ["a", "b"],
                "state": {"positions": [0.0, 0.0], "velocities": [0.0, 0.0], "efforts": [0.0, 0.0]},
            });
            writeln!(writer, "{hello}").unwrap();
            streams.push((writer, BufReader::new(stream), vec![0.0_f64, 0.0]));
        }
        for _ in 0..answer_steps {
            let mut steps = Vec::new();
            for (_, reader, _) in &mut streams {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                steps.push(serde_json::from_str::<Value>(&line).unwrap());
            }
            for ((writer, _, positions), step) in streams.iter_mut().zip(&steps) {
                let seconds = step["seconds"].as_f64().unwrap();
                for (position, target) in positions
                    .iter_mut()
                    .zip(step["positions"].as_array().unwrap())
                {
                    *position += (target.as_f64().unwrap() - *position) * (seconds / 0.05).min(1.0);
                }
                let state = json!({"positions": positions, "velocities": [0.0, 0.0], "efforts": [0.0, 0.0]});
                writeln!(writer, "{state}").unwrap();
            }
        }
        // WHY: Silence: keep the sockets open and answer nothing.
        let _ = shutdown_receiver.recv();
    });
    (shutdown_sender, simulator_thread)
}

fn sim_config(reply_timeout_seconds: f64) -> ControllerConfig {
    let mut config = test_config().into_input();
    config.sim_plant = Some(hebbian_rua_controller::config::SimPlantConfig {
        connect_timeout_seconds: 5.0,
        reply_timeout_seconds,
        real_time: true,
    });
    ControllerConfig::try_from(config).unwrap()
}

fn sim_setups(
    directory: &Path,
    reply_timeout_seconds: f64,
) -> Vec<(ControlGroupSetup<hebbian_rua_simulator::SocketPlant>, Link)> {
    use hebbian_rua_simulator::{SimTimeouts, SocketPlant};
    let control = control();
    let listeners: Vec<_> = ["left", "right"]
        .into_iter()
        .map(|name| {
            let path = directory.join(format!("{name}.plant.sock"));
            (name, std::os::unix::net::UnixListener::bind(path).unwrap())
        })
        .collect();
    listeners
        .into_iter()
        .map(|(name, listener)| {
            let config = sim_config(reply_timeout_seconds);
            let plant = SocketPlant::accept(
                &listener,
                &config.driven_joints,
                config.joint_count,
                SimTimeouts {
                    connect: Duration::from_secs(5),
                    reply: Duration::from_secs_f64(reply_timeout_seconds),
                    real_time: true,
                },
                || false,
            )
            .unwrap();
            let (link, link_endpoint) = Link::new(&config, Arc::clone(&control)).unwrap();
            let mut link_endpoint = Some(link_endpoint);
            let endpoint = link_endpoint.take().unwrap();
            (
                ControlGroupSetup::new(name.to_owned(), config, plant, endpoint),
                link,
            )
        })
        .collect()
}

#[test]
fn control_groups_in_one_simulator_follow_commands_with_time_driven_by_its_replies() {
    let directory = tempfile::tempdir().unwrap();
    let (simulator_shutdown, simulator) = fake_simulator(directory.path(), 100_000);
    let (mut setups, links): (Vec<_>, Vec<_>) =
        sim_setups(directory.path(), 2.0).into_iter().unzip();
    let mut left_config = setups[0].config.clone().into_input();
    left_config.enable_checks = Some(hebbian_contracts::EnableChecks {
        preflight_drift_limit_radians: 0.02,
        enable_drift_limit_radians: 0.05,
    });
    setups[0].config = ControllerConfig::try_from(left_config).unwrap();
    let left_handle = links[0].handle();
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&shutdown);
    let loop_thread = std::thread::spawn(move || {
        let reports = run_control_groups(&mut setups, None, &stop);
        for (setup, link) in setups.into_iter().zip(links) {
            assert_eq!(setup.config.trace_directory, test_config().trace_directory);
            link.close();
        }
        reports
    });
    let mut client = LinkClient::connect(&left_handle);
    client.command(Command::Enable);
    client.read_until(in_mode(ControlGroupMode::Holding));
    let motion = client.command(Command::StartLiveMotion {
        target: hebbian_contracts::LiveTarget::Joints {
            positions: vec![0.8, 0.0],
            gripper_angle: None,
        },
        joint_speed: None,
    });
    client.read_until(|event| matches!(event, Event::State(sample) if sample.mode == ControlGroupMode::Moving && sample.positions[0] > 0.02));
    let redirected = client.command(Command::UpdateLiveMotion {
        command_id: motion.command_id.clone(),
        sequence: 2,
        target: hebbian_contracts::LiveTarget::Joints {
            positions: vec![0.4, -0.2],
            gripper_angle: None,
        },
    });
    assert_eq!(motion.command_id, redirected.command_id);
    client.read_until(|event| {
        matches!(event, Event::State(Sample { positions, .. })
            if (positions[0] - 0.4).abs() < 0.02 && (positions[1] + 0.2).abs() < 0.02)
    });
    client.command(Command::FinishLiveMotion {
        command_id: motion.command_id,
    });
    client.read_until(in_mode(ControlGroupMode::Holding));
    shutdown.store(true, Ordering::Relaxed);
    let reports = loop_thread.join().unwrap();
    assert!(reports.iter().all(|(_, report)| report.trip.is_none()));
    for (name, report) in &reports {
        let expected_directory = Path::new(&test_config().trace_directory).join(name);
        assert_eq!(
            report.trace.as_ref().unwrap().path.parent(),
            Some(expected_directory.as_path())
        );
    }
    drop(simulator_shutdown);
    simulator.join().unwrap();
}

#[test]
fn a_simulator_that_stops_answering_trips_the_control_groups_instead_of_hanging_the_loop() {
    let directory = tempfile::tempdir().unwrap();
    let (simulator_shutdown, simulator) = fake_simulator(directory.path(), 20);
    let (mut setups, links): (Vec<_>, Vec<_>) =
        sim_setups(directory.path(), 0.3).into_iter().unzip();
    let started = Instant::now();
    let reports = run_control_groups(
        &mut setups,
        Some(Duration::from_secs(10)),
        &AtomicBool::new(false),
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the loop must not wait out its run time"
    );
    for link in links {
        link.close();
    }
    assert!(reports.iter().all(|(_, report)| {
        report
            .trip
            .as_deref()
            .is_some_and(|reason| reason.contains("did not answer"))
    }));
    drop(simulator_shutdown);
    simulator.join().unwrap();
}

struct SwitchedBusPlant {
    inner: NoPhysicsStandIn,
    bus_down: Arc<AtomicBool>,
    released: Arc<AtomicBool>,
}

impl Plant for SwitchedBusPlant {
    // CONSTRAINT: Model a hardware bus: simulator pacing deliberately treats a lost peer
    // as terminal instead of exercising hardware reconnection and torque hold.
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        anyhow::ensure!(!self.bus_down.load(Ordering::Relaxed), "bus down");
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

    fn release(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.released.store(true, Ordering::Relaxed);
        self.inner.release(permit)
    }
}

#[test]
fn bus_outages_do_not_release_torque() {
    let mut configuration = test_config().into_input();
    // WHY: Exercise bus recovery, without an unrelated host scheduling trip winning
    // the race on a shared CI runner. Production profiles are unchanged.
    configuration.loop_deadline_seconds = 5.0;
    let config = ControllerConfig::try_from(configuration).unwrap();
    let (link, link_endpoint) = Link::new(&config, control()).unwrap();
    let mut link_endpoint = Some(link_endpoint);
    let handle = link.handle();
    let bus_down = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    let mut plant = SwitchedBusPlant {
        inner: NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
        bus_down: Arc::clone(&bus_down),
        released: Arc::clone(&released),
    };
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let loop_shutdown_requested = Arc::clone(&shutdown_requested);
    let loop_thread = std::thread::spawn(move || {
        let report = run(
            &mut plant,
            &mut link_endpoint,
            &config,
            Some(Duration::from_secs(30)),
            &loop_shutdown_requested,
        );
        link.close();
        report
    });
    let mut client = LinkClient::connect(&handle);
    client.command(Command::Enable);
    client.read_until(in_mode(ControlGroupMode::Holding));

    bus_down.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(150));
    bus_down.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !released.load(Ordering::Relaxed),
        "a short outage keeps torque"
    );

    bus_down.store(true, Ordering::Relaxed);
    client.read_until(in_mode(ControlGroupMode::Disconnected));
    shutdown_requested.store(true, Ordering::Relaxed);
    let report = loop_thread.join().unwrap();
    assert!(
        !released.load(Ordering::Relaxed),
        "a long outage keeps torque"
    );
    assert!(
        report
            .trip
            .is_some_and(|reason| reason.contains("bus down"))
    );
}

#[test]
fn a_signal_returns_the_arm_to_rest_and_releases_it_before_the_run_ends() {
    let config = test_config();
    let (link, link_endpoint) = Link::new(&config, control()).unwrap();
    let mut link_endpoint = Some(link_endpoint);
    let handle = link.handle();
    let released = Arc::new(AtomicBool::new(false));
    let signalled = Arc::new(AtomicBool::new(false));
    let mut plant = SwitchedBusPlant {
        inner: NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
        bus_down: Arc::new(AtomicBool::new(false)),
        released: Arc::clone(&released),
    };
    let signal = Arc::clone(&signalled);
    let loop_thread = std::thread::spawn(move || {
        let report = run(
            &mut plant,
            &mut link_endpoint,
            &config,
            Some(Duration::from_secs(30)),
            &signal,
        );
        link.close();
        report
    });
    let mut client = LinkClient::connect(&handle);
    client.command(Command::Enable);
    client.read_until(in_mode(ControlGroupMode::Holding));
    let away = client.command(Command::Move {
        label: "away_from_rest".into(),
        plan: straight_plan("away_from_rest", [0.0, 0.0], [0.5, 0.0]),
        joint_speed: hebbian_contracts::JointSpeed::new(1.0).unwrap(),
        path_limited: None,
        pose_limited: None,
    });
    client.read_until(|event| {
        matches!(event, Event::Record(record) if record.command_id == away.command_id && record.outcome() == Some(CommandOutcome::Completed))
    });
    client.read_until(|event| {
        matches!(event, Event::State(sample) if sample.positions[0] > 0.3 && matches!(sample.mode, ControlGroupMode::Moving | ControlGroupMode::Holding))
    });

    let started = Instant::now();
    signalled.store(true, Ordering::Relaxed);
    loop_thread.join().unwrap();
    let returned = client.read_until(|event| {
        matches!(event, Event::State(sample) if sample.positions[0].abs() < 0.05 && matches!(sample.mode, ControlGroupMode::Moving | ControlGroupMode::Holding))
    });
    assert!(
        matches!(returned, Event::State(ref sample) if sample.positions[0].abs() < 0.05),
        "{returned:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(released.load(Ordering::Relaxed));
}
