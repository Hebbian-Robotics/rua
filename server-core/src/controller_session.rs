use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use hebbian_contracts::{Event, RejectionReason};

use crate::controller_bridge::LoopArm;
use crate::controller_endpoint::ControllerEndpoint;
use crate::controller_transport::{
    ControllerAnswer, ControllerConnection, ControllerEvent, ControllerInstanceId,
    ControllerMessage, ControllerRequestId,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_FEEDBACK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct SessionArm {
    pub handle: LoopArm,
    pub feedback_timeout: Duration,
}

pub struct ControllerEvents {
    pub(crate) stopped: Arc<AtomicBool>,
    pub(crate) outbound: SyncSender<ControllerMessage>,
    messages: Receiver<ControllerMessage>,
    capacity: usize,
}

impl ControllerEvents {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (outbound, messages) = sync_channel(capacity);
        Self {
            stopped: Arc::new(AtomicBool::new(false)),
            outbound,
            messages,
            capacity,
        }
    }

    pub fn endpoint(
        &self,
        arm: String,
        socket: &impl ControllerConnection,
    ) -> io::Result<(LoopArm, ControllerEndpoint)> {
        let samples = self.publisher(arm.clone(), socket.duplicate()?);
        let logs = self.publisher(arm, socket.duplicate()?);
        let (_, returned_samples) = std::sync::mpsc::channel();
        Ok(ControllerEndpoint::channel(
            returned_samples,
            move |sample| samples(Event::State(sample)),
            move |event| logs(Event::from(event)),
        ))
    }

    fn publisher(
        &self,
        arm: String,
        socket: impl ControllerConnection,
    ) -> impl Fn(Event) + Send + Sync + 'static {
        let outbound = self.outbound.clone();
        let stopped = Arc::clone(&self.stopped);
        let socket = std::sync::Mutex::new(socket);
        move |event| {
            let message = ControllerMessage::Event(ControllerEvent::new(arm.clone(), event));
            if let Err(error) = outbound.try_send(message)
                && !matches!(error, TrySendError::Full(ControllerMessage::Event(
                    ControllerEvent { event, .. }
                )) if matches!(*event, Event::State(_)))
                && !stopped.swap(true, Ordering::AcqRel)
                && let Ok(socket) = socket.lock()
            {
                let _ = socket.close();
            }
        }
    }
}

fn close_connection(stream: &impl ControllerConnection, stopped: &AtomicBool) {
    stopped.store(true, Ordering::Release);
    let _ = stream.close();
}

fn write_controller_messages(
    mut transport: impl ControllerConnection,
    instance: ControllerInstanceId,
    messages: std::sync::mpsc::Receiver<ControllerMessage>,
    arms: &BTreeMap<String, SessionArm>,
    ready_to_accept: &AtomicBool,
    startup_event_limit: usize,
) -> io::Result<()> {
    let mut awaiting: BTreeSet<String> = arms.keys().cloned().collect();
    let mut first_samples = BTreeMap::new();
    let mut startup_events = Vec::new();
    let mut ready = false;
    for message in messages {
        if ready {
            transport.send_message(instance, message)?;
            continue;
        }
        match message {
            ControllerMessage::Event(ControllerEvent {
                ref arm, ref event, ..
            }) => match **event {
                Event::State(ref sample) => {
                    if sample.mode != hebbian_contracts::ArmMode::Disabled
                        || sample.fault.is_some()
                        || sample.positions.is_empty()
                        || sample
                            .positions
                            .iter()
                            .any(|position| !position.is_finite())
                    {
                        return Err(io::Error::other(format!(
                            "Arm {arm} did not start disabled with healthy feedback"
                        )));
                    }
                    awaiting.remove(arm);
                    first_samples.insert(arm.clone(), (Instant::now(), message));
                }
                Event::Snapshot { .. }
                | Event::Resync { .. }
                | Event::Record(_)
                | Event::Mode { .. }
                | Event::Rejected { .. }
                | Event::Tripped { .. }
                | Event::ControllerUnavailable { .. }
                | Event::ControllerAvailable => {
                    if startup_events.len() >= startup_event_limit {
                        return Err(io::Error::other("Too many controller startup events"));
                    }
                    startup_events.push(message);
                }
            },
            ControllerMessage::Ready
            | ControllerMessage::Shutdown
            | ControllerMessage::Request { .. }
            | ControllerMessage::Answer { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Unexpected message before controller readiness",
                ));
            }
        }
        if awaiting.is_empty() {
            for (arm, (sampled_at, _)) in &first_samples {
                let timeout = arms[arm].feedback_timeout;
                if sampled_at.elapsed() > timeout {
                    awaiting.insert(arm.clone());
                }
            }
        }
        if awaiting.is_empty() {
            ready_to_accept.store(true, Ordering::Release);
            transport.send_message(instance, ControllerMessage::Ready)?;
            for event in startup_events.drain(..) {
                transport.send_message(instance, event)?;
            }
            for (_, (_, sample)) in std::mem::take(&mut first_samples) {
                transport.send_message(instance, sample)?;
            }
            ready = true;
        }
    }
    Ok(())
}

// ROBOT-SAFETY: Stop the control loop when the controller transport returns, including on protocol failure.
#[expect(
    clippy::needless_pass_by_value,
    reason = "This function owns the connected controller lifecycle and its cleanup."
)]
pub fn serve_controller_session(
    socket: impl ControllerConnection,
    instance: ControllerInstanceId,
    arms: BTreeMap<String, SessionArm>,
    events: ControllerEvents,
    shutdown_requested: &AtomicBool,
    maximum_in_flight: usize,
) -> io::Result<()> {
    socket.set_controller_write_timeout(WRITE_TIMEOUT)?;
    let ControllerEvents {
        stopped,
        outbound,
        messages,
        capacity,
    } = events;
    let inflight = Arc::new(AtomicUsize::new(0));
    let mut reader = socket.duplicate()?;
    let writer_socket = socket.duplicate()?;
    let writer_failure_socket = socket.duplicate()?;
    let writer_stop = Arc::clone(&stopped);
    let writer_arms = arms.clone();
    let ready_to_accept = Arc::new(AtomicBool::new(false));
    let writer_ready = Arc::clone(&ready_to_accept);
    // CONSTRAINT: The supervisor ends the process if a stalled loop prevents transport shutdown.
    thread::spawn(move || {
        if let Err(error) = write_controller_messages(
            writer_socket,
            instance,
            messages,
            &writer_arms,
            &writer_ready,
            capacity,
        ) {
            tracing::error!(%error, "Controller output failed");
            close_connection(&writer_failure_socket, &writer_stop);
        }
    });
    let mut last_request: Option<ControllerRequestId> = None;
    let result = (|| loop {
        if stopped.load(Ordering::Acquire) {
            break Err(io::Error::other("Controller event transport stopped"));
        }
        let (request_id, arm, request) = match reader.receive_message(instance) {
            Ok(ControllerMessage::Shutdown) => {
                shutdown_requested.store(true, Ordering::Release);
                continue;
            }
            Ok(ControllerMessage::Request {
                request_id,
                arm,
                request,
            }) => (request_id, arm, request),
            Ok(_) => {
                break Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Expected a controller request",
                ));
            }
            Err(error) => break Err(error),
        };
        if !ready_to_accept.load(Ordering::Acquire) {
            break Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Controller received a command before it was ready",
            ));
        }
        if last_request.is_some_and(|last| request_id.0 <= last.0) {
            break Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Controller request ID was repeated or out of order",
            ));
        }
        last_request = Some(request_id);
        if inflight.fetch_add(1, Ordering::AcqRel) >= maximum_in_flight {
            inflight.fetch_sub(1, Ordering::AcqRel);
            break Err(io::Error::other("Too many controller requests in flight"));
        }
        let answer = arms.get(&arm).map_or_else(
            || {
                Err(ControllerAnswer::Refused {
                    reason: RejectionReason::InvalidTarget,
                    detail: format!("No arm {arm}"),
                })
            },
            |arm| arm.handle.submit(request),
        );
        let outbound = outbound.clone();
        let inflight = Arc::clone(&inflight);
        let socket = socket.duplicate()?;
        let stopped = Arc::clone(&stopped);
        thread::spawn(move || {
            let sent = match answer
                .map_or_else(Ok, crate::controller_bridge::PendingLoopAnswer::wait)
            {
                Ok(answer) => outbound
                    .send(ControllerMessage::Answer { request_id, answer })
                    .is_ok(),
                Err(error) => {
                    tracing::error!(%error, "The control loop dropped a request without answering");
                    false
                }
            };
            if !sent {
                close_connection(&socket, &stopped);
            }
            inflight.fetch_sub(1, Ordering::AcqRel);
        });
    })();
    close_connection(&socket, &stopped);
    result
}
