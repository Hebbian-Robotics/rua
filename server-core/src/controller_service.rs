use std::collections::{BTreeMap, BTreeSet};
use std::io;
#[cfg(test)]
use std::net::{Shutdown, TcpStream};
#[cfg(test)]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use hebbian_contracts::{Event, RejectionReason};

use crate::control_link::Link;
use crate::control_link::LinkHandle;
use crate::controller_bridge::ServerSession;
#[cfg(test)]
use crate::controller_transport::ControllerTransport;
use crate::controller_transport::{
    ControllerAnswer, ControllerEvent, ControllerInstanceId, ControllerMessage, ControllerRequestId,
};
use crate::lease::Lease;

const OUTBOUND_CAPACITY: usize = 512;
const MAXIMUM_IN_FLIGHT_REQUESTS: usize = 128;
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const SERVER_POLL: Duration = Duration::from_millis(5);
const INITIAL_FEEDBACK_TIMEOUT: Duration = Duration::from_secs(10);
const UNGUARDED_FEEDBACK_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROLLER_READY_TIMEOUT: Duration = Duration::from_secs(60);
const CONTROLLER_SHUTDOWN_TIMEOUT: Duration =
    crate::control_loop::SHUTDOWN_TIMEOUT.saturating_add(WRITE_TIMEOUT);

// CONSTRAINT: Clones share one blocking connection. Closing any clone must wake
// a reader blocked on another clone. The caller authenticates the connected peer.
pub trait ControllerConnection: Send + 'static {
    fn send_message(
        &mut self,
        instance: ControllerInstanceId,
        message: ControllerMessage,
    ) -> io::Result<()>;
    fn receive_message(&mut self, instance: ControllerInstanceId) -> io::Result<ControllerMessage>;
    fn duplicate(&self) -> io::Result<Self>
    where
        Self: Sized;
    fn set_controller_write_timeout(&self, timeout: Duration) -> io::Result<()>;
    fn close(&self) -> io::Result<()>;
}

#[cfg(test)]
impl ControllerConnection for UnixStream {
    fn send_message(
        &mut self,
        instance: ControllerInstanceId,
        message: ControllerMessage,
    ) -> io::Result<()> {
        ControllerTransport::new(self, instance).send(message)
    }

    fn receive_message(&mut self, instance: ControllerInstanceId) -> io::Result<ControllerMessage> {
        ControllerTransport::new(self, instance).receive()
    }

    fn duplicate(&self) -> io::Result<Self> {
        self.try_clone()
    }

    fn set_controller_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.set_write_timeout(Some(timeout))
    }

    fn close(&self) -> io::Result<()> {
        self.shutdown(Shutdown::Both)
    }
}

#[cfg(test)]
impl ControllerConnection for TcpStream {
    fn send_message(
        &mut self,
        instance: ControllerInstanceId,
        message: ControllerMessage,
    ) -> io::Result<()> {
        ControllerTransport::new(self, instance).send(message)
    }

    fn receive_message(&mut self, instance: ControllerInstanceId) -> io::Result<ControllerMessage> {
        ControllerTransport::new(self, instance).receive()
    }

    fn duplicate(&self) -> io::Result<Self> {
        self.try_clone()
    }

    fn set_controller_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.set_write_timeout(Some(timeout))
    }

    fn close(&self) -> io::Result<()> {
        self.shutdown(Shutdown::Both)
    }
}

fn close_connection(stream: &impl ControllerConnection, stopped: &AtomicBool) {
    stopped.store(true, Ordering::Release);
    let _ = stream.close();
}

fn check_feedback_deadlines(
    feedback_times: &BTreeMap<String, Option<Instant>>,
    links: &BTreeMap<String, Arc<Link>>,
    started_at: Instant,
) -> io::Result<()> {
    for (arm, last_feedback) in feedback_times {
        let timeout = last_feedback.map_or(INITIAL_FEEDBACK_TIMEOUT, |_| {
            links[arm]
                .handle()
                .config()
                .guard_timing
                .map_or(UNGUARDED_FEEDBACK_TIMEOUT, |guard| guard.heartbeat_timeout)
        });
        if last_feedback.unwrap_or(started_at).elapsed() > timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "No fresh feedback from {arm} for {:.1} seconds",
                    timeout.as_secs_f64()
                ),
            ));
        }
    }
    Ok(())
}

fn wait_for_controller_ready(
    messages: &Receiver<io::Result<ControllerMessage>>,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    let startup_deadline = Instant::now() + CONTROLLER_READY_TIMEOUT;
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Server is shutting down",
            ));
        }
        if Instant::now() >= startup_deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Controller did not report fresh disabled feedback",
            ));
        }
        match messages.recv_timeout(SERVER_POLL) {
            Ok(Ok(ControllerMessage::Ready)) => return Ok(()),
            Ok(Ok(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Controller did not report readiness first",
                ));
            }
            Ok(Err(error)) => return Err(error),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("Controller reader stopped"));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn close_subscriptions(
    socket: &impl ControllerConnection,
    stopped: &AtomicBool,
    subscriptions: Vec<(LinkHandle, u64)>,
) {
    close_connection(socket, stopped);
    for (link, client) in subscriptions {
        link.disconnect(client);
    }
}

fn read_controller_messages(
    socket: impl ControllerConnection,
    instance: ControllerInstanceId,
) -> Receiver<io::Result<ControllerMessage>> {
    let (incoming, messages) = sync_channel(OUTBOUND_CAPACITY);
    thread::spawn(move || {
        let mut reader = socket;
        loop {
            let received = reader.receive_message(instance);
            let failed = received.is_err();
            if incoming.send(received).is_err() || failed {
                break;
            }
        }
    });
    messages
}

fn publish_controller_event(
    links: &BTreeMap<String, Arc<Link>>,
    feedback_times: &mut BTreeMap<String, Option<Instant>>,
    ControllerEvent {
        arm,
        event,
        rest_gripper_angle,
    }: ControllerEvent,
) -> io::Result<()> {
    let link = links.get(&arm).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Controller reported an unknown arm",
        )
    })?;
    if let Event::State(mut sample) = *event {
        sample.rest_gripper_angle = rest_gripper_angle;
        feedback_times.insert(arm, Some(Instant::now()));
        link.publish_sample(sample);
    } else {
        let logged = hebbian_contracts::LoggedEvent::from_event(*event).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Controller sent an invalid event",
            )
        })?;
        link.publish_log(logged);
    }
    Ok(())
}

fn controller_connection_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

// INVARIANT: Issued only after readiness is received and the session is activated.
pub struct ReadyController {
    _verified: (),
}

impl ReadyController {
    pub fn restore_motion_authority(&self, lease: &Lease) {
        lease.controller_ready();
    }

    pub fn restore_group_motion_authority(&self, lease: &Lease, group: &str) {
        lease.controller_group_ready(group);
    }
}

// ROBOT-SAFETY: The controller must exclusively own the bus and complete startup checks before admitting commands. Fence handoffs before invalidating the server lease on disconnect.
#[expect(
    clippy::needless_pass_by_value,
    reason = "This session owns and shuts down the connected socket on return."
)]
pub fn serve_server_connection(
    socket: impl ControllerConnection,
    instance: ControllerInstanceId,
    session: &mut ServerSession,
    links: &BTreeMap<String, Arc<Link>>,
    shutdown: &AtomicBool,
    on_ready: impl FnOnce(ReadyController),
    on_unavailable: impl FnOnce(),
) -> io::Result<()> {
    socket.set_controller_write_timeout(WRITE_TIMEOUT)?;
    let writer_socket = socket.duplicate()?;
    let messages = read_controller_messages(socket.duplicate()?, instance);
    if let Err(error) = wait_for_controller_ready(&messages, shutdown)
        .and_then(|()| session.activate(instance).map_err(io::Error::other))
    {
        let _ = socket.close();
        return Err(error);
    }
    on_ready(ReadyController { _verified: () });
    let mut writer = writer_socket;
    let started_at = Instant::now();
    let mut feedback_times: BTreeMap<String, Option<Instant>> =
        links.keys().map(|name| (name.clone(), None)).collect();
    let mut shutdown_deadline = None;
    let mut on_unavailable = Some(on_unavailable);
    let result = (|| -> io::Result<()> {
        loop {
            if let Some(deadline) = shutdown_deadline {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Controller shutdown timed out",
                    ));
                }
            } else if shutdown.load(Ordering::Acquire) {
                session.suspend();
                if let Some(on_unavailable) = on_unavailable.take() {
                    on_unavailable();
                }
                if let Err(error) = writer.send_message(instance, ControllerMessage::Shutdown) {
                    return if controller_connection_closed(&error) {
                        Ok(())
                    } else {
                        Err(error)
                    };
                }
                shutdown_deadline = Some(Instant::now() + CONTROLLER_SHUTDOWN_TIMEOUT);
            } else {
                check_feedback_deadlines(&feedback_times, links, started_at)?;
                if let Some(message) = session.next_message() {
                    writer.send_message(instance, message)?;
                }
            }
            match messages.recv_timeout(SERVER_POLL) {
                Ok(Ok(ControllerMessage::Answer { request_id, answer })) => {
                    if !session.answer(instance, request_id, answer, |arm, record| {
                        if let Some(link) = links.get(arm) {
                            link.ensure_controller_record(record.clone());
                        }
                    }) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Controller returned an unexpected reply",
                        ));
                    }
                }
                Ok(Ok(ControllerMessage::Event(event))) => {
                    publish_controller_event(links, &mut feedback_times, event)?;
                }
                Ok(Ok(ControllerMessage::Request { .. } | ControllerMessage::Shutdown)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Controller sent a request to the server",
                    ));
                }
                Ok(Ok(ControllerMessage::Ready)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Controller repeated its readiness message",
                    ));
                }
                Ok(Err(error)) => {
                    if shutdown.load(Ordering::Acquire) && controller_connection_closed(&error) {
                        return Ok(());
                    }
                    return Err(error);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("Controller reader stopped"));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    })();
    session.disconnect();
    if let Some(on_unavailable) = on_unavailable {
        on_unavailable();
    }
    let _ = socket.close();
    result
}

fn forward_events(
    arm: String,
    link: &LinkHandle,
    messages: SyncSender<ControllerMessage>,
    socket: impl ControllerConnection,
    stopped: Arc<AtomicBool>,
) -> u64 {
    let (client, mut events) = link.connect(OUTBOUND_CAPACITY);
    thread::spawn(move || {
        while let Some(frame) = events.blocking_recv() {
            if !matches!(frame.event, Event::State(_)) && !frame.event.is_logged() {
                continue;
            }
            let message = ControllerMessage::Event(ControllerEvent::new(arm.clone(), frame.event));
            match messages.try_send(message) {
                Ok(()) => {}
                // INVARIANT: Samples may be skipped, but losing a logged outcome would make
                // the server's command history unreliable.
                Err(TrySendError::Full(ControllerMessage::Event(ControllerEvent {
                    event,
                    ..
                }))) if matches!(*event, Event::State(_)) => {}
                Err(_) => {
                    close_connection(&socket, &stopped);
                    return;
                }
            }
        }
        if !stopped.load(Ordering::Acquire) {
            close_connection(&socket, &stopped);
        }
    });
    client
}

fn write_controller_messages(
    mut transport: impl ControllerConnection,
    instance: ControllerInstanceId,
    messages: std::sync::mpsc::Receiver<ControllerMessage>,
    arms: &BTreeMap<String, LinkHandle>,
    ready_to_accept: &AtomicBool,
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
                    if startup_events.len() >= OUTBOUND_CAPACITY {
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
                let timeout = arms[arm]
                    .config()
                    .guard_timing
                    .map_or(UNGUARDED_FEEDBACK_TIMEOUT, |guard| guard.heartbeat_timeout);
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
    clippy::too_many_lines,
    reason = "This function owns the connected controller lifecycle and its cleanup."
)]
pub fn serve_controller(
    socket: impl ControllerConnection,
    instance: ControllerInstanceId,
    arms: &BTreeMap<String, LinkHandle>,
    shutdown_requested: &AtomicBool,
) -> io::Result<()> {
    socket.set_controller_write_timeout(WRITE_TIMEOUT)?;
    let stopped = Arc::new(AtomicBool::new(false));
    let inflight = Arc::new(AtomicUsize::new(0));
    let (outbound, messages) = sync_channel::<ControllerMessage>(OUTBOUND_CAPACITY);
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
        ) {
            tracing::error!(%error, "Controller output failed");
            close_connection(&writer_failure_socket, &writer_stop);
        }
    });
    let mut subscriptions = Vec::new();
    for (arm, link) in arms {
        let client = forward_events(
            arm.clone(),
            link,
            outbound.clone(),
            socket.duplicate()?,
            Arc::clone(&stopped),
        );
        subscriptions.push((link.clone(), client));
    }
    let mut reader = socket.duplicate()?;
    let mut last_request: Option<ControllerRequestId> = None;
    let result = loop {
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
        if inflight.fetch_add(1, Ordering::AcqRel) >= MAXIMUM_IN_FLIGHT_REQUESTS {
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
            |link| link.controller_loop_arm().submit(request),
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
    };
    close_subscriptions(&socket, &stopped, subscriptions);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm::ArmCore;
    use crate::config::{ControllerConfig, TEST_CONFIG};
    use crate::control_link::Link;
    use crate::controller_transport::ControllerRequest;
    use crate::handoff::apply_single_request;
    use crate::lease::{LEASE, Lease};
    use hebbian_contracts::Command;
    use std::time::Instant;

    fn publish_disabled_feedback(
        link: Arc<Link>,
        stopped: Arc<AtomicBool>,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let mut sample = hebbian_contracts::Sample::blank();
                sample.positions = vec![0.0, 0.0];
                link.publish_sample(sample);
                thread::sleep(Duration::from_millis(10));
            }
        })
    }

    #[test]
    fn readiness_waits_for_fresh_disabled_loop_feedback() {
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let (link, _endpoint) = Link::new(&config, Arc::new(Lease::new(LEASE))).unwrap();
        let link = Arc::new(link);
        let arms = BTreeMap::from([("arm".to_owned(), link.handle())]);
        let (server_socket, controller_socket) = UnixStream::pair().unwrap();
        server_socket
            .set_read_timeout(Some(Duration::from_millis(150)))
            .unwrap();
        let instance = ControllerInstanceId([3; 16]);
        let service = thread::spawn(move || {
            serve_controller(controller_socket, instance, &arms, &AtomicBool::new(false))
        });
        let mut server = ControllerTransport::new(server_socket, instance);
        assert!(
            server.receive().is_err(),
            "preflight alone must not report readiness"
        );
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher = publish_disabled_feedback(Arc::clone(&link), Arc::clone(&publishing));
        assert!(matches!(
            server.receive().unwrap(),
            ControllerMessage::Ready
        ));
        publishing.store(true, Ordering::Release);
        publisher.join().unwrap();
        drop(server);
        assert!(service.join().unwrap().is_err());
        Arc::try_unwrap(link).ok().unwrap().close();
    }

    #[test]
    fn a_controller_executes_a_request_once_and_rejects_a_repeated_id() {
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let (link, endpoint) = Link::new(&config, Arc::new(Lease::new(LEASE))).unwrap();
        let link = Arc::new(link);
        let inbox = endpoint.inbox;
        let arms = BTreeMap::from([("arm".to_owned(), link.handle())]);
        let (server_socket, controller_socket) = UnixStream::pair().unwrap();
        server_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let instance = ControllerInstanceId([7; 16]);
        let service = thread::spawn(move || {
            serve_controller(controller_socket, instance, &arms, &AtomicBool::new(false))
        });
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher = publish_disabled_feedback(Arc::clone(&link), Arc::clone(&publishing));
        let mut server = ControllerTransport::new(server_socket, instance);
        assert!(matches!(
            server.receive().unwrap(),
            ControllerMessage::Ready
        ));
        publishing.store(true, Ordering::Release);
        publisher.join().unwrap();
        let request = || ControllerMessage::Request {
            request_id: ControllerRequestId(0),
            arm: "arm".into(),
            request: ControllerRequest::Submit {
                command: Command::Enable,
                trace_context: None,
            },
        };
        server.send(request()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let admitted = loop {
            if let Some(request) = inbox.next() {
                break request;
            }
            assert!(Instant::now() < deadline, "the request reached the loop");
            thread::sleep(Duration::from_millis(1));
        };
        let mut core = ArmCore::new(crate::arm::Limits::from(&config), |_| {});
        apply_single_request(admitted, &mut core);
        loop {
            if matches!(
                server.receive().unwrap(),
                ControllerMessage::Answer {
                    request_id: ControllerRequestId(0),
                    answer: ControllerAnswer::Submitted(_)
                }
            ) {
                break;
            }
        }
        server.send(request()).unwrap();
        assert!(service.join().unwrap().is_err());
        assert!(
            inbox.next().is_none(),
            "the repeated command was not enqueued"
        );
        Arc::try_unwrap(link).ok().unwrap().close();
    }

    #[test]
    fn a_lost_loop_reply_closes_the_connection_without_sending_a_refusal() {
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let (link, endpoint) = Link::new(&config, Arc::new(Lease::new(LEASE))).unwrap();
        let link = Arc::new(link);
        let arms = BTreeMap::from([("arm".to_owned(), link.handle())]);
        let (server_socket, controller_socket) = UnixStream::pair().unwrap();
        server_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let instance = ControllerInstanceId([8; 16]);
        let service = thread::spawn(move || {
            serve_controller(controller_socket, instance, &arms, &AtomicBool::new(false))
        });
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher = publish_disabled_feedback(Arc::clone(&link), Arc::clone(&publishing));
        let mut server = ControllerTransport::new(server_socket, instance);
        assert!(matches!(
            server.receive().unwrap(),
            ControllerMessage::Ready
        ));
        publishing.store(true, Ordering::Release);
        publisher.join().unwrap();

        server
            .send(ControllerMessage::Request {
                request_id: ControllerRequestId(0),
                arm: "arm".into(),
                request: ControllerRequest::Submit {
                    command: Command::Enable,
                    trace_context: None,
                },
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(request) = endpoint.inbox.next() {
                drop(request);
                break;
            }
            assert!(Instant::now() < deadline, "the request reached the loop");
            thread::sleep(Duration::from_millis(1));
        }

        let received = loop {
            match server.receive() {
                Ok(ControllerMessage::Event(_)) => {}
                outcome => break outcome,
            }
        };
        drop(server);
        assert!(service.join().unwrap().is_err());
        assert!(
            received.as_ref().is_err_and(controller_connection_closed),
            "{received:?}"
        );
        Arc::try_unwrap(link).ok().unwrap().close();
    }

    fn assert_saved_jaw_feedback_reaches_server(controller_link: &Link, server_link: &Link) {
        let mut holding_sample = hebbian_contracts::Sample::blank();
        holding_sample.mode = hebbian_contracts::ArmMode::Holding;
        holding_sample.positions = vec![0.0, 0.0];
        holding_sample.hold_pose = Some(holding_sample.positions.clone());
        holding_sample.rest_pose = holding_sample.hold_pose.clone();
        holding_sample.rest_gripper_angle = Some(0.4);
        controller_link.publish_sample(holding_sample);

        let server_handle = server_link.handle();
        let feedback_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let sample = server_handle
                .wait_for_fresh_sample(Duration::from_millis(10))
                .unwrap();
            if sample.mode == hebbian_contracts::ArmMode::Holding {
                assert_eq!(sample.rest_gripper_angle, Some(0.4));
                break;
            }
            assert!(Instant::now() < feedback_deadline);
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Keep the command and disconnect assertions in one session lifecycle."
    )]
    fn server_and_controller_exchange_a_command_and_fence_requests_on_tcp_disconnect() {
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let server_lease = Arc::new(Lease::new(LEASE));
        server_lease.controller_lost();
        let (server_link, server_arm) =
            Link::for_server(&config, Arc::clone(&server_lease)).unwrap();
        let server_link = Arc::new(server_link);
        let (controller_link, controller_endpoint) =
            Link::new(&config, Arc::new(Lease::new(LEASE))).unwrap();
        let controller_link = Arc::new(controller_link);
        let mut session = ServerSession::new(BTreeMap::from([("arm".into(), server_arm)]));
        let server_links = BTreeMap::from([("arm".into(), Arc::clone(&server_link))]);
        let controller_links = BTreeMap::from([("arm".into(), controller_link.handle())]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let controller_socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_socket, _) = listener.accept().unwrap();
        let disconnect_socket = server_socket.try_clone().unwrap();
        let instance = ControllerInstanceId([9; 16]);
        let callback_lease = Arc::clone(&server_lease);
        let (notify_ready, readiness) = sync_channel(1);
        let server = thread::spawn(move || {
            serve_server_connection(
                server_socket,
                instance,
                &mut session,
                &server_links,
                &AtomicBool::new(false),
                |ready| {
                    ready.restore_motion_authority(&callback_lease);
                    notify_ready.send(()).unwrap();
                },
                || callback_lease.controller_lost(),
            )
        });
        let controller = thread::spawn(move || {
            serve_controller(
                controller_socket,
                instance,
                &controller_links,
                &AtomicBool::new(false),
            )
        });
        assert!(server_lease.with_captured_lease(None, || {}).is_none());
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher =
            publish_disabled_feedback(Arc::clone(&controller_link), Arc::clone(&publishing));
        readiness.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(server_lease.with_captured_lease(None, || {}).is_some());
        let deadline = Instant::now() + Duration::from_secs(3);
        let pending = loop {
            if let Ok(pending) =
                server_link
                    .controller_loop_arm()
                    .submit(ControllerRequest::Submit {
                        command: Command::Enable,
                        trace_context: None,
                    })
            {
                break pending;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        };
        let admitted = loop {
            if let Some(request) = controller_endpoint.inbox.next() {
                break request;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        };
        publishing.store(true, Ordering::Release);
        publisher.join().unwrap();
        let mut core = ArmCore::new(crate::arm::Limits::from(&config), |_| {});
        apply_single_request(admitted, &mut core);
        let ControllerAnswer::Submitted(record) = pending.wait().unwrap() else {
            panic!("command was not accepted")
        };
        let command_id = record.command_id.clone();

        assert_saved_jaw_feedback_reaches_server(&controller_link, &server_link);
        disconnect_socket.shutdown(Shutdown::Both).unwrap();
        assert!(server.join().unwrap().is_err());
        assert!(controller.join().unwrap().is_err());
        server_link.controller_unavailable("Controller exited".into());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let recorded = runtime
            .block_on(server_link.handle().find_record(command_id))
            .expect("accepted record survived controller loss");
        assert_eq!(
            recorded.outcome(),
            Some(hebbian_contracts::CommandOutcome::Interrupted)
        );
        assert!(server_lease.with_captured_lease(None, || {}).is_none());
        assert!(
            server_link
                .controller_loop_arm()
                .submit(ControllerRequest::Submit {
                    command: Command::Enable,
                    trace_context: None
                })
                .is_err()
        );
        Arc::try_unwrap(controller_link).ok().unwrap().close();
        Arc::try_unwrap(server_link).ok().unwrap().close();
    }
}
