#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "This integration-test target may abort on failed setup or unexpected outcomes."
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hebbian_contracts::{Command, CommandRecord, Event, Frame};
use hebbian_rua_controller::control_link::{Link, LinkHandle};
use hebbian_rua_controller::control_loop::{ControlGroupSetup, run_control_groups};
use hebbian_rua_controller::controller_transport::{ControllerAnswer, ControllerRequest};
use hebbian_rua_controller::plant::Plant;
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::error::TryRecvError;

const QUEUE_CAPACITY: usize = 10_000;
const WAIT: Duration = Duration::from_secs(10);

pub struct LinkClient {
    handle: LinkHandle,
    client: u64,
    frames: Receiver<Frame>,
}

impl LinkClient {
    pub fn connect(handle: &LinkHandle) -> Self {
        let (client, frames) = handle.connect(QUEUE_CAPACITY);
        Self {
            handle: handle.clone(),
            client,
            frames,
        }
    }

    pub fn submit(&self, request: ControllerRequest) -> ControllerAnswer {
        match self.handle.controller_loop_control_group().submit(request) {
            Ok(pending) => pending.wait().expect("the control loop answered"),
            Err(refusal) => refusal,
        }
    }

    pub fn command(&self, command: Command) -> CommandRecord {
        match self.submit(ControllerRequest::Submit {
            command: Box::new(command),
            fencing_token: 0,
            trace_context: None,
        }) {
            ControllerAnswer::Submitted(record) => *record,
            answer @ (ControllerAnswer::ControlHandoffReadiness(_)
            | ControllerAnswer::CancelledCommand
            | ControllerAnswer::ActionStep(_)
            | ControllerAnswer::Refused { .. }) => panic!("command was not accepted: {answer:?}"),
        }
    }

    pub fn snapshot(&self) {
        self.handle.snapshot(self.client);
    }

    pub fn next_frame(&mut self) -> Frame {
        let deadline = Instant::now() + WAIT;
        loop {
            match self.frames.try_recv() {
                Ok(frame) => return frame,
                Err(TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "no frame in {WAIT:?}");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TryRecvError::Disconnected) => panic!("the controller dropped the client"),
            }
        }
    }

    pub fn read_until(&mut self, mut done: impl FnMut(&Event) -> bool) -> Event {
        let deadline = Instant::now() + WAIT;
        loop {
            assert!(Instant::now() < deadline, "no matching event in {WAIT:?}");
            let event = self.next_frame().event;
            if done(&event) {
                return event;
            }
        }
    }
}

// INVARIANT: Stop simulated control groups as soon as the test finishes, including after a panic.
pub struct RunningControlGroups {
    shutdown_requested: Arc<AtomicBool>,
    loop_thread: Option<JoinHandle<()>>,
}

impl RunningControlGroups {
    pub fn start<ControlGroupPlant: Plant + Send + 'static>(
        control_groups_and_links: Vec<(ControlGroupSetup<ControlGroupPlant>, Link)>,
    ) -> Self {
        let (mut control_groups, links): (Vec<_>, Vec<_>) =
            control_groups_and_links.into_iter().unzip();
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let loop_shutdown_requested = Arc::clone(&shutdown_requested);
        let loop_thread = std::thread::spawn(move || {
            run_control_groups(
                &mut control_groups,
                Some(Duration::from_secs(30)),
                &loop_shutdown_requested,
            );
            for link in links {
                link.close();
            }
        });
        Self {
            shutdown_requested,
            loop_thread: Some(loop_thread),
        }
    }
}

impl Drop for RunningControlGroups {
    fn drop(&mut self) {
        self.shutdown_requested.store(true, Ordering::Relaxed);
        if let Some(loop_thread) = self.loop_thread.take() {
            let result = loop_thread.join();
            if !std::thread::panicking() {
                result.expect("the simulated control loop did not panic");
            }
        }
    }
}
