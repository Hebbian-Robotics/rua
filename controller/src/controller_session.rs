use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use hebbian_contracts::{ControlGroupMode, Event, RejectionReason, Sample};

use crate::controller_bridge::LoopControlGroup;
use crate::controller_endpoint::ControllerEndpoint;
use crate::controller_transport::{
    ControllerAnswer, ControllerConnection, ControllerEvent, ControllerInstanceId,
    ControllerMessage, ControllerRequestId,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_FEEDBACK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct SessionControlGroup {
    pub handle: LoopControlGroup,
    pub feedback_timeout: Duration,
    pub(crate) recycled: Option<SyncSender<Sample>>,
}

type PendingMessages = Arc<std::sync::Mutex<std::collections::VecDeque<ControllerMessage>>>;

#[derive(Clone)]
pub(crate) struct Outbound {
    pending: PendingMessages,
    notify: SyncSender<()>,
    capacity: usize,
}

impl Outbound {
    // INVARIANT: One token per queued message, including after replacement. No socket I/O is
    // performed under this lock, even when the peer stops reading.
    pub(crate) fn publish(
        &self,
        message: ControllerMessage,
    ) -> io::Result<Option<ControllerMessage>> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("Controller output poisoned"))?;
        let replaced = crate::feedback::enqueue(&mut pending, message, delivery);
        if pending.len() > self.capacity {
            // WHY: Make space for reliable outcomes before dropping any of them.
            let Some(index) = pending
                .iter()
                .position(|frame| matches!(delivery(frame), crate::feedback::Delivery::Sample(_)))
            else {
                pending.pop_back();
                return Err(io::Error::other("Controller output full"));
            };
            return Ok(pending.remove(index));
        }
        if replaced.is_none() {
            self.notify
                .try_send(())
                .map_err(|_| io::Error::other("Controller output closed"))?;
        }
        Ok(replaced)
    }
}

struct Messages {
    pending: PendingMessages,
    wake: Receiver<()>,
}

impl Iterator for Messages {
    type Item = ControllerMessage;

    fn next(&mut self) -> Option<Self::Item> {
        self.wake.recv().ok()?;
        self.pending.lock().ok()?.pop_front()
    }
}

pub struct ControllerEvents {
    pub(crate) stopped: Arc<AtomicBool>,
    pub(crate) outbound: Outbound,
    messages: Messages,
    capacity: usize,
}

impl ControllerEvents {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (notify, wake) = sync_channel(capacity);
        let pending = PendingMessages::default();
        let outbound = Outbound {
            pending: pending.clone(),
            notify,
            capacity,
        };
        let messages = Messages { pending, wake };
        Self {
            stopped: Arc::new(AtomicBool::new(false)),
            outbound,
            messages,
            capacity,
        }
    }

    fn endpoint(
        &self,
        control_group: String,
        socket: &impl ControllerConnection,
    ) -> io::Result<(SessionControlGroup, ControllerEndpoint)> {
        let (recycle_sample, returned_samples) = sync_channel(4);
        let samples = self.publisher(
            control_group.clone(),
            socket.duplicate()?,
            Some(recycle_sample.clone()),
        );
        let logs = self.publisher(control_group, socket.duplicate()?, None);
        let (handle, endpoint) = ControllerEndpoint::channel(
            returned_samples,
            move |sample| samples(Event::State(sample)),
            move |event| logs(Event::from(event)),
        );
        Ok((
            SessionControlGroup {
                handle,
                feedback_timeout: DEFAULT_FEEDBACK_TIMEOUT,
                recycled: Some(recycle_sample),
            },
            endpoint,
        ))
    }

    fn publisher(
        &self,
        control_group: String,
        socket: impl ControllerConnection,
        recycle_sample: Option<SyncSender<Sample>>,
    ) -> impl Fn(Event) + Send + Sync + 'static {
        let outbound = self.outbound.clone();
        let stopped = Arc::clone(&self.stopped);
        let socket = std::sync::Mutex::new(socket);
        move |event| {
            let message =
                ControllerMessage::Event(ControllerEvent::new(control_group.clone(), event));
            match outbound.publish(message) {
                Ok(Some(ControllerMessage::Event(ControllerEvent { event, .. }))) => {
                    if let (Some(recycle), Event::State(sample)) = (&recycle_sample, *event) {
                        let _ = recycle.try_send(sample);
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    if !stopped.swap(true, Ordering::AcqRel)
                        && let Ok(socket) = socket.lock()
                    {
                        let _ = socket.close();
                    }
                }
            }
        }
    }
}

fn close_connection(stream: &impl ControllerConnection, stopped: &AtomicBool) {
    stopped.store(true, Ordering::Release);
    let _ = stream.close();
}

fn recycle_feedback(
    message: ControllerMessage,
    control_groups: &BTreeMap<String, SessionControlGroup>,
) {
    if let ControllerMessage::Event(ControllerEvent {
        control_group,
        event,
        ..
    }) = message
        && let Event::State(sample) = *event
        && let Some(recycled) = control_groups
            .get(&control_group)
            .and_then(|control_group| control_group.recycled.as_ref())
    {
        let _ = recycled.try_send(sample);
    }
}

fn startup_ready(sample: &Sample, independent_motor: bool) -> Result<bool, &'static str> {
    // ROBOT-SAFETY: The motor runtime can report an idle disconnected bus before
    // positions exist. The control group core still refuses motion while disconnected.
    if sample.mode == ControlGroupMode::Disconnected && sample.recovery_issue.is_none() {
        return Ok(independent_motor && sample.idle_disconnected());
    }
    let recovery = sample.mode == ControlGroupMode::Disconnected && sample.recovery_issue.is_some();
    let healthy = matches!(
        sample.mode,
        ControlGroupMode::Disabled | ControlGroupMode::Holding
    ) && sample.fault.is_none();
    if !(recovery || healthy)
        || sample.positions.is_empty()
        || sample
            .positions
            .iter()
            .any(|position| !position.is_finite())
    {
        return Err("did not report safe, healthy feedback for controller readiness");
    }
    Ok(true)
}

fn delivery(message: &ControllerMessage) -> crate::feedback::Delivery<'_> {
    use crate::feedback::Delivery;
    match message {
        ControllerMessage::Answer { .. } => Delivery::Reply,
        ControllerMessage::Event(event) if event.is_sample() => {
            Delivery::Sample(&event.control_group)
        }
        ControllerMessage::Ready(_)
        | ControllerMessage::Activated(_)
        | ControllerMessage::Shutdown
        | ControllerMessage::Request { .. }
        | ControllerMessage::Event(_) => Delivery::Ordered,
    }
}

fn write_controller_messages(
    mut transport: impl ControllerConnection,
    instance: ControllerInstanceId,
    messages: Messages,
    control_groups: &BTreeMap<String, SessionControlGroup>,
    ready_to_accept: &AtomicBool,
    startup_event_limit: usize,
) -> io::Result<()> {
    let mut awaiting: BTreeSet<String> = control_groups.keys().cloned().collect();
    let mut first_samples = BTreeMap::new();
    let mut startup_events = Vec::new();
    let mut ready = false;
    for message in messages {
        if ready {
            transport.send_message(instance, &message)?;
            recycle_feedback(message, control_groups);
            continue;
        }
        match message {
            ControllerMessage::Event(ControllerEvent {
                ref control_group,
                ref event,
                ..
            }) => match **event {
                Event::State(ref sample) => {
                    if !startup_ready(sample, transport.motor_runtime_id().is_some()).map_err(
                        |reason| {
                            io::Error::other(format!("Control group {control_group} {reason}"))
                        },
                    )? {
                        awaiting.insert(control_group.clone());
                        if let Some((_, previous)) = first_samples.remove(control_group) {
                            recycle_feedback(previous, control_groups);
                        }
                        recycle_feedback(message, control_groups);
                        continue;
                    }
                    awaiting.remove(control_group);
                    if let Some((_, previous)) =
                        first_samples.insert(control_group.clone(), (Instant::now(), message))
                    {
                        recycle_feedback(previous, control_groups);
                    }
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
            ControllerMessage::Ready(_)
            | ControllerMessage::Activated(_)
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
            for (control_group, (sampled_at, _)) in &first_samples {
                let timeout = control_groups[control_group].feedback_timeout;
                if sampled_at.elapsed() > timeout {
                    awaiting.insert(control_group.clone());
                }
            }
        }
        if awaiting.is_empty() {
            ready_to_accept.store(true, Ordering::Release);
            let readiness = ControllerMessage::Ready(transport.motor_runtime_id());
            transport.send_message(instance, &readiness)?;
            for event in startup_events.drain(..) {
                transport.send_message(instance, &event)?;
            }
            for (_, (_, sample)) in std::mem::take(&mut first_samples) {
                transport.send_message(instance, &sample)?;
                recycle_feedback(sample, control_groups);
            }
            ready = true;
        }
    }
    Ok(())
}

// ROBOT-SAFETY: Stop the control loop when the controller transport returns, including on protocol failure.
#[expect(
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    reason = "This function owns the connected controller lifecycle and its cleanup."
)]
pub fn serve_controller_session(
    socket: impl ControllerConnection,
    instance: ControllerInstanceId,
    control_groups: BTreeMap<String, SessionControlGroup>,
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
    let writer_control_groups = control_groups.clone();
    let ready_to_accept = Arc::new(AtomicBool::new(false));
    let writer_ready = Arc::clone(&ready_to_accept);
    // CONSTRAINT: The supervisor ends the process if a stalled loop prevents transport shutdown.
    let writer_thread = thread::Builder::new().name("rua controller writer".into());
    #[cfg(target_os = "espidf")]
    let writer_thread = writer_thread.stack_size(48 * 1024);
    writer_thread.spawn(move || {
        if let Err(error) = write_controller_messages(
            writer_socket,
            instance,
            messages,
            &writer_control_groups,
            &writer_ready,
            capacity,
        ) {
            tracing::error!(%error, "Controller output failed");
            close_connection(&writer_failure_socket, &writer_stop);
        }
    })?;
    let mut last_request: Option<ControllerRequestId> = None;
    let result = (|| loop {
        if stopped.load(Ordering::Acquire) {
            break Err(io::Error::other("Controller event transport stopped"));
        }
        let (request_id, control_group, request) = match reader.receive_message(instance) {
            Ok(ControllerMessage::Shutdown) => {
                shutdown_requested.store(true, Ordering::Release);
                continue;
            }
            Ok(ControllerMessage::Request {
                request_id,
                control_group,
                request,
            }) => (request_id, control_group, request),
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
        let answer = control_groups.get(&control_group).map_or_else(
            || {
                Err(ControllerAnswer::Refused {
                    reason: RejectionReason::InvalidTarget,
                    detail: format!("No control group {control_group}"),
                })
            },
            |control_group| control_group.handle.submit(request),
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
                    .publish(ControllerMessage::Answer { request_id, answer })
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

pub fn run_control_group_session(
    socket: impl ControllerConnection,
    instance: ControllerInstanceId,
    name: String,
    configuration: crate::config::ControllerConfig,
    plant: impl crate::plant::Plant,
) -> anyhow::Result<()> {
    use crate::control_loop::{ControlGroupSetup, run_connected_control_group};
    use anyhow::Context;

    let close_socket = socket.duplicate()?;
    let events = ControllerEvents::new(32);
    let (control_group, control_endpoint) = events.endpoint(name.clone(), &socket)?;
    let mut setup = ControlGroupSetup::new(name.clone(), configuration, plant, control_endpoint);
    let shutdown = AtomicBool::new(false);
    let disconnected = AtomicBool::new(false);

    thread::scope(|scope| -> anyhow::Result<()> {
        let session_thread = thread::Builder::new().name("rua link".into());
        #[cfg(target_os = "espidf")]
        let session_thread = session_thread.stack_size(48 * 1024);
        let service = session_thread.spawn_scoped(scope, || {
            let result = serve_controller_session(
                socket,
                instance,
                BTreeMap::from([(name, control_group)]),
                events,
                &shutdown,
                8,
            );
            disconnected.store(true, Ordering::Release);
            result
        })?;
        let report = run_connected_control_group(&mut setup, &shutdown, &disconnected);
        close_socket.close()?;
        let session = service
            .join()
            .map_err(|_| anyhow::anyhow!("Controller session panicked"))?;
        if let Some(trip) = report.trip {
            anyhow::bail!("{trip}");
        }
        if !shutdown.load(Ordering::Acquire) {
            session.context("Cloud controller session ended")?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturated_output_keeps_latest_state_per_arm_and_sends_reply_first() -> io::Result<()> {
        let ControllerEvents {
            outbound, messages, ..
        } = ControllerEvents::new(3);
        for position in 0..100 {
            for control_group in ["left", "right"] {
                let mut sample = Sample::blank();
                sample.positions = vec![f64::from(position)];
                outbound.publish(ControllerMessage::Event(ControllerEvent::new(
                    control_group.into(),
                    Event::State(sample),
                )))?;
            }
        }
        outbound.publish(ControllerMessage::Answer {
            request_id: ControllerRequestId(1),
            answer: ControllerAnswer::CancelledCommand,
        })?;
        drop(outbound);
        let mut delivered = messages;
        assert!(matches!(
            delivered.next(),
            Some(ControllerMessage::Answer { .. })
        ));
        for expected_control_group in ["left", "right"] {
            let Some(ControllerMessage::Event(event)) = delivered.next() else {
                panic!("Missing sample")
            };
            assert_eq!(event.control_group, expected_control_group);
            assert!(matches!(*event.event, Event::State(ref sample) if sample.positions == [99.0]));
        }
        assert!(delivered.next().is_none());
        Ok(())
    }

    #[test]
    fn only_an_idle_independent_motor_can_attach_without_positions() {
        let mut sample = Sample::blank();
        sample.mode = ControlGroupMode::Disconnected;
        assert_eq!(startup_ready(&sample, true), Ok(false));
        sample.disconnected_while_disabled = true;
        assert_eq!(startup_ready(&sample, true), Ok(true));
        assert_eq!(startup_ready(&sample, false), Ok(false));
        sample.active_command = Some("pending".into());
        assert_eq!(startup_ready(&sample, true), Ok(false));
        assert!(startup_ready(&Sample::blank(), true).is_err());
    }
}
