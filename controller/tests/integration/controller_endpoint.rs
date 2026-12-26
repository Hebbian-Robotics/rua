#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "The integration test stops at the first setup or controller failure."
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use hebbian_contracts::{Command, ControlGroupMode, Event};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::run;
use hebbian_rua_controller::controller_bridge::LoopControlGroup;
use hebbian_rua_controller::controller_endpoint::ControllerEndpoint;
use hebbian_rua_controller::controller_transport::{ControllerAnswer, ControllerRequest};
use hebbian_rua_controller::plant::{Feedback, NoPhysicsStandIn, Pacing, Plant, PlantWritePermit};

const FAULT: &str = "servo overtemperature";

struct FaultingPlant {
    inner: NoPhysicsStandIn,
    fault_active: Arc<AtomicBool>,
}

impl Plant for FaultingPlant {
    fn pacing(&self) -> Pacing {
        self.inner.pacing()
    }

    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        self.inner.read_feedback_into(feedback)?;
        if self.fault_active.load(Ordering::Relaxed) {
            feedback.temperatures_celsius = vec![70.0, 31.0];
            feedback.fault = Some(FAULT.into());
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

fn wait_for_event(events: &Receiver<Event>, mut matches: impl FnMut(&Event) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the controller emits the expected event");
        if matches(&event) {
            return;
        }
    }
}

fn submit(control_group: &LoopControlGroup, command: Command) {
    let answer = control_group
        .submit(ControllerRequest::Submit {
            command: Box::new(command),
            fencing_token: 0,
            trace_context: None,
        })
        .unwrap()
        .wait()
        .unwrap();
    assert!(
        matches!(answer, ControllerAnswer::Submitted(_)),
        "{answer:?}"
    );
}

#[test]
fn the_controller_endpoint_drives_motion_and_reports_a_persistent_fault_until_shutdown() {
    let trace_directory = tempfile::tempdir().unwrap();
    let mut input = ControllerConfig::parse(include_str!("../support/minimal_controller.json"))
        .unwrap()
        .into_input();
    input.trace_directory = trace_directory.path().to_str().unwrap().to_owned();
    let config = ControllerConfig::try_from(input).unwrap();

    let (_return_samples, returned_samples) = channel();
    let (publish_logs, events) = channel();
    let publish_samples = publish_logs.clone();
    let (control_group, endpoint) = ControllerEndpoint::channel(
        returned_samples,
        move |sample| {
            let _ = publish_samples.send(Event::State(sample));
        },
        move |logged| {
            let _ = publish_logs.send(Event::from(logged));
        },
    );

    let shutdown = Arc::new(AtomicBool::new(false));
    let fault = Arc::new(AtomicBool::new(false));
    let loop_shutdown = Arc::clone(&shutdown);
    let plant_fault = Arc::clone(&fault);
    let controller = std::thread::spawn(move || {
        let mut plant = FaultingPlant {
            inner: NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
            fault_active: plant_fault,
        };
        run(
            &mut plant,
            &mut Some(endpoint),
            &config,
            Some(Duration::from_secs(10)),
            &loop_shutdown,
        )
    });

    submit(&control_group, Command::Enable);
    wait_for_event(
        &events,
        |event| matches!(event, Event::State(sample) if sample.mode == ControlGroupMode::Holding),
    );
    submit(
        &control_group,
        Command::StartLiveMotion {
            target: hebbian_contracts::LiveTarget::Joints {
                gripper_angle: None,
                positions: vec![0.25, 0.0],
            },
            joint_speed: None,
        },
    );
    wait_for_event(
        &events,
        |event| matches!(event, Event::State(sample) if sample.positions[0] > 0.05),
    );

    fault.store(true, Ordering::Relaxed);
    let mut trips = 0;
    for _ in 0..3 {
        wait_for_event(&events, |event| match event {
            Event::Tripped { reason } => {
                assert_eq!(reason, FAULT);
                trips += 1;
                false
            }
            Event::State(sample) if sample.fault.is_some() => {
                assert_eq!(sample.fault.as_deref(), Some(FAULT));
                assert_eq!(sample.active_trip.as_deref(), Some(FAULT));
                assert_eq!(sample.temperatures_celsius, [70.0, 31.0]);
                true
            }
            Event::State(_)
            | Event::Snapshot { .. }
            | Event::Resync { .. }
            | Event::Record(_)
            | Event::Mode { .. }
            | Event::Rejected { .. }
            | Event::ControllerUnavailable { .. }
            | Event::ControllerAvailable => false,
        });
    }
    shutdown.store(true, Ordering::Relaxed);
    let report = controller.join().unwrap();
    assert_eq!(report.trip.as_deref(), Some(FAULT));
    trips += events
        .try_iter()
        .filter(|event| matches!(event, Event::Tripped { .. }))
        .count();
    assert_eq!(trips, 1);
}
