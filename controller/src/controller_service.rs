use std::collections::BTreeMap;
use std::io;
#[cfg(test)]
use std::net::{Shutdown, TcpStream};
#[cfg(test)]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use hebbian_contracts::Event;

use crate::control_link::Link;
use crate::control_link::LinkHandle;
use crate::controller_bridge::ServerSession;
#[cfg(test)]
use crate::controller_transport::ControllerTransport;
use crate::controller_transport::{
    ControllerConnection, ControllerEvent, ControllerInstanceId, ControllerMessage,
    MotorAttachmentId, MotorRuntimeId,
};
use crate::motion_authority::MotionAuthority;

const OUTBOUND_CAPACITY: usize = 512;
const MAXIMUM_IN_FLIGHT_REQUESTS: usize = 128;
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const SERVER_POLL: Duration = Duration::from_millis(5);
const INITIAL_FEEDBACK_TIMEOUT: Duration = Duration::from_secs(10);
const UNGUARDED_FEEDBACK_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROLLER_READY_TIMEOUT: Duration = Duration::from_secs(60);
const CONTROLLER_SHUTDOWN_TIMEOUT: Duration =
    crate::control_loop::SHUTDOWN_TIMEOUT.saturating_add(WRITE_TIMEOUT);

#[cfg(test)]
impl ControllerConnection for UnixStream {
    fn send_message(
        &mut self,
        instance: ControllerInstanceId,
        message: &ControllerMessage,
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
        message: &ControllerMessage,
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
    for (control_group, last_feedback) in feedback_times {
        let timeout = last_feedback.map_or(INITIAL_FEEDBACK_TIMEOUT, |_| {
            links[control_group]
                .handle()
                .config()
                .guard_timing
                .map_or(UNGUARDED_FEEDBACK_TIMEOUT, |guard| guard.heartbeat_timeout)
        });
        if last_feedback.unwrap_or(started_at).elapsed() > timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "No fresh feedback from {control_group} for {:.1} seconds",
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
    links: &BTreeMap<String, Arc<Link>>,
    on_startup_issue: impl Fn(String),
) -> io::Result<Option<MotorRuntimeId>> {
    let mut startup_deadline = Instant::now() + CONTROLLER_READY_TIMEOUT;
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
                "Controller did not report fresh, settled feedback",
            ));
        }
        match messages.recv_timeout(SERVER_POLL) {
            Ok(Ok(ControllerMessage::Ready(id))) => return Ok(id),
            Ok(Ok(ControllerMessage::Event(ControllerEvent {
                control_group,
                event,
                ..
            }))) => {
                let Event::ControllerUnavailable { reason } = *event else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Unexpected controller startup event",
                    ));
                };
                if !links.contains_key(&control_group) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Unknown controller startup control group",
                    ));
                }
                on_startup_issue(reason);
                startup_deadline = Instant::now() + CONTROLLER_READY_TIMEOUT;
            }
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
        control_group,
        event,
        rest_gripper_angle,
    }: ControllerEvent,
) -> io::Result<()> {
    let link = links.get(&control_group).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Controller reported an unknown control group",
        )
    })?;
    if let Event::State(mut sample) = *event {
        if let (Some(configured), Some(reported)) =
            (link.configured_effort_unit(), sample.effort_unit)
            && configured != reported
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Control group {control_group} reported effort in {reported:?}, expected {configured:?}"
                ),
            ));
        }
        sample.rest_gripper_angle = rest_gripper_angle;
        feedback_times.insert(control_group, Some(Instant::now()));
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

#[must_use]
pub fn controller_connection_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

// INVARIANT: Issued only after readiness is received and the session is activated.
pub struct ReadyController {
    motor_runtime_id: Option<MotorRuntimeId>,
    attachment: Option<MotorAttachmentId>,
}

impl ReadyController {
    fn activate(
        session: &mut ServerSession,
        instance: ControllerInstanceId,
        motor_runtime_id: Option<MotorRuntimeId>,
    ) -> io::Result<Self> {
        session.activate(instance).map_err(io::Error::other)?;
        Ok(Self {
            motor_runtime_id,
            attachment: motor_runtime_id
                .map(|_| MotorAttachmentId(*uuid::Uuid::new_v4().as_bytes())),
        })
    }

    #[must_use]
    pub fn matches_attachment(&self, expected: MotorAttachmentId) -> bool {
        self.attachment == Some(expected)
    }

    #[must_use]
    pub fn motor_runtime_id(&self) -> Option<MotorRuntimeId> {
        self.motor_runtime_id
    }

    pub fn restore_motion_authority(&self, motion_authority: &MotionAuthority) {
        motion_authority.controller_ready();
    }

    pub fn restore_group_motion_authority(&self, motion_authority: &MotionAuthority, group: &str) {
        motion_authority.controller_group_ready(group);
    }
}

// ROBOT-SAFETY: The controller must exclusively own the bus and complete startup checks before admitting commands. Fence handoffs before invalidating the server motion authority on disconnect.
#[expect(
    clippy::needless_pass_by_value,
    clippy::too_many_arguments,
    reason = "This session owns and shuts down the connected socket on return."
)]
pub fn serve_server_connection(
    socket: impl ControllerConnection,
    instance: ControllerInstanceId,
    session: &mut ServerSession,
    links: &BTreeMap<String, Arc<Link>>,
    shutdown: &AtomicBool,
    on_startup_issue: impl Fn(String),
    on_ready: impl FnOnce(ReadyController),
    on_unavailable: impl FnOnce(),
) -> io::Result<()> {
    socket.set_controller_write_timeout(WRITE_TIMEOUT)?;
    let mut writer = socket.duplicate()?;
    let messages = read_controller_messages(socket.duplicate()?, instance);
    let ready = wait_for_controller_ready(&messages, shutdown, links, on_startup_issue)
        .and_then(|id| ReadyController::activate(session, instance, id))
        .inspect_err(|_| {
            let _ = socket.close();
        })?;
    let attachment = ready.attachment;
    on_ready(ready);
    let started_at = Instant::now();
    let mut feedback_times: BTreeMap<String, Option<Instant>> =
        links.keys().map(|name| (name.clone(), None)).collect();
    let mut shutdown_deadline = None;
    let mut on_unavailable = Some(on_unavailable);
    let result = (|| -> io::Result<()> {
        // INVARIANT: Only an activated server session can end a motor handoff window.
        if let Some(attachment) = attachment {
            writer.send_message(instance, &ControllerMessage::Activated(attachment))?;
        }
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
                if let Err(error) = writer.send_message(instance, &ControllerMessage::Shutdown) {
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
                    writer.send_message(instance, &message)?;
                }
            }
            match messages.recv_timeout(SERVER_POLL) {
                Ok(Ok(ControllerMessage::Answer { request_id, answer })) => {
                    if !session.answer(instance, request_id, answer, |control_group, record| {
                        if let Some(link) = links.get(control_group) {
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
                Ok(Ok(
                    ControllerMessage::Request { .. }
                    | ControllerMessage::Shutdown
                    | ControllerMessage::Activated(_),
                )) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Controller sent a request to the server",
                    ));
                }
                Ok(Ok(ControllerMessage::Ready(_))) => {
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
    control_group: String,
    link: &LinkHandle,
    messages: crate::controller_session::Outbound,
    socket: impl ControllerConnection,
    stopped: Arc<AtomicBool>,
) -> u64 {
    let (client, mut events) = link.connect(OUTBOUND_CAPACITY);
    thread::spawn(move || {
        while let Some(frame) = events.blocking_recv() {
            if !matches!(frame.event, Event::State(_)) && !frame.event.is_logged() {
                continue;
            }
            let message =
                ControllerMessage::Event(ControllerEvent::new(control_group.clone(), frame.event));
            if messages.publish(message).is_err() {
                close_connection(&socket, &stopped);
                return;
            }
        }
        if !stopped.load(Ordering::Acquire) {
            close_connection(&socket, &stopped);
        }
    });
    client
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "The session owns the connected socket."
)]
pub fn serve_controller(
    socket: impl ControllerConnection,
    instance: ControllerInstanceId,
    control_groups: &BTreeMap<String, LinkHandle>,
    shutdown_requested: &AtomicBool,
) -> io::Result<()> {
    use crate::controller_session::{
        ControllerEvents, SessionControlGroup, serve_controller_session,
    };

    let events = ControllerEvents::new(OUTBOUND_CAPACITY);
    let stopped = Arc::clone(&events.stopped);
    let mut subscriptions = Vec::new();
    let mut session_control_groups = BTreeMap::new();
    let result = (|| {
        for (control_group, link) in control_groups {
            let client = forward_events(
                control_group.clone(),
                link,
                events.outbound.clone(),
                socket.duplicate()?,
                Arc::clone(&stopped),
            );
            subscriptions.push((link.clone(), client));
            session_control_groups.insert(
                control_group.clone(),
                SessionControlGroup {
                    handle: link.controller_loop_control_group(),
                    recycled: None,
                    feedback_timeout: link
                        .config()
                        .guard_timing
                        .map_or(UNGUARDED_FEEDBACK_TIMEOUT, |guard| guard.heartbeat_timeout),
                },
            );
        }
        serve_controller_session(
            socket.duplicate()?,
            instance,
            session_control_groups,
            events,
            shutdown_requested,
            MAXIMUM_IN_FLIGHT_REQUESTS,
        )
    })();
    close_subscriptions(&socket, &stopped, subscriptions);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ControllerConfig, TEST_CONFIG};
    use crate::control_group::ControlGroupCore;
    use crate::control_link::Link;
    use crate::control_loop::apply_single_request;
    use crate::controller_transport::{ControllerAnswer, ControllerRequest, ControllerRequestId};
    use crate::motion_authority::MotionAuthority;
    use hebbian_contracts::{Command, ControlGroupMode};
    use std::time::Instant;

    fn publish_feedback(
        link: Arc<Link>,
        stopped: Arc<AtomicBool>,
        mode: ControlGroupMode,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                let mut sample = hebbian_contracts::Sample::blank();
                sample.mode = mode;
                sample.positions = vec![0.0, 0.0];
                link.publish_sample(sample);
                thread::sleep(Duration::from_millis(10));
            }
        })
    }

    #[test]
    fn conflicting_effort_units_cannot_refresh_controller_feedback() {
        use hebbian_contracts::{EffortUnit, Sample, SimulationModelConfig};

        let mut input = ControllerConfig::parse(TEST_CONFIG).unwrap().into_input();
        input.simulation_model = Some(SimulationModelConfig {
            effort_unit: EffortUnit::NewtonMetres,
            initial_joint_positions_radians: None,
            gripper_force_fraction: None,
        });
        let config = ControllerConfig::try_from(input).unwrap();
        let (link, _endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let links = BTreeMap::from([("arm".to_owned(), Arc::new(link))]);
        let mut feedback_times = BTreeMap::from([("arm".to_owned(), None)]);
        let mut sample = Sample::blank();
        sample.positions = vec![0.0, 0.0];
        sample.velocities = vec![0.0, 0.0];
        sample.efforts = vec![0.1, 0.2];
        sample.effort_unit = Some(EffortUnit::PercentOfRatedLoad);
        let event = ControllerEvent::new("arm".to_owned(), Event::State(sample));
        let error = publish_controller_event(&links, &mut feedback_times, event).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("effort"));
        assert_eq!(feedback_times["arm"], None);
    }

    #[test]
    fn startup_fault_is_reported_while_waiting_for_readiness() {
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let (link, _endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let links = BTreeMap::from([("arm".to_owned(), Arc::new(link))]);
        let (send, messages) = sync_channel(2);
        let (issues, reported) = sync_channel(1);
        let startup = thread::spawn(move || {
            wait_for_controller_ready(&messages, &AtomicBool::new(false), &links, |issue| {
                issues.send(issue).unwrap();
            })
        });
        send.send(Ok(ControllerMessage::Event(ControllerEvent::new(
            "arm".to_owned(),
            Event::ControllerUnavailable {
                reason: "No motor feedback".to_owned(),
            },
        ))))
        .unwrap();
        assert_eq!(
            reported.recv_timeout(Duration::from_secs(1)).unwrap(),
            "No motor feedback"
        );
        assert!(!startup.is_finished());
        send.send(Ok(ControllerMessage::Ready(None))).unwrap();
        startup.join().unwrap().unwrap();
    }

    #[test]
    fn readiness_waits_for_fresh_disabled_loop_feedback() {
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let (link, _endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let link = Arc::new(link);
        let control_groups = BTreeMap::from([("arm".to_owned(), link.handle())]);
        let (server_socket, controller_socket) = UnixStream::pair().unwrap();
        server_socket
            .set_read_timeout(Some(Duration::from_millis(150)))
            .unwrap();
        let instance = ControllerInstanceId([3; 16]);
        let service = thread::spawn(move || {
            serve_controller(
                controller_socket,
                instance,
                &control_groups,
                &AtomicBool::new(false),
            )
        });
        let mut server = ControllerTransport::new(server_socket, instance);
        assert!(
            server.receive().is_err(),
            "preflight alone must not report readiness"
        );
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher = publish_feedback(
            Arc::clone(&link),
            Arc::clone(&publishing),
            ControlGroupMode::Disabled,
        );
        assert!(matches!(
            server.receive().unwrap(),
            ControllerMessage::Ready(None)
        ));
        publishing.store(true, Ordering::Release);
        publisher.join().unwrap();
        drop(server);
        assert!(service.join().unwrap().is_err());
        Arc::try_unwrap(link).ok().unwrap().close();
    }

    #[test]
    fn settled_holding_feedback_is_ready() {
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let (link, _endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let link = Arc::new(link);
        let control_groups = BTreeMap::from([("arm".to_owned(), link.handle())]);
        let (server_socket, controller_socket) = UnixStream::pair().unwrap();
        server_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let instance = ControllerInstanceId([17; 16]);
        let service = thread::spawn(move || {
            serve_controller(
                controller_socket,
                instance,
                &control_groups,
                &AtomicBool::new(false),
            )
        });
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher = publish_feedback(
            Arc::clone(&link),
            Arc::clone(&publishing),
            ControlGroupMode::Holding,
        );
        let mut server = ControllerTransport::new(server_socket, instance);
        assert!(matches!(
            server.receive(),
            Ok(ControllerMessage::Ready(None))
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
        let (link, endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let link = Arc::new(link);
        let inbox = endpoint.inbox;
        let control_groups = BTreeMap::from([("arm".to_owned(), link.handle())]);
        let (server_socket, controller_socket) = UnixStream::pair().unwrap();
        server_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let instance = ControllerInstanceId([7; 16]);
        let service = thread::spawn(move || {
            serve_controller(
                controller_socket,
                instance,
                &control_groups,
                &AtomicBool::new(false),
            )
        });
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher = publish_feedback(
            Arc::clone(&link),
            Arc::clone(&publishing),
            ControlGroupMode::Disabled,
        );
        let mut server = ControllerTransport::new(server_socket, instance);
        assert!(matches!(
            server.receive().unwrap(),
            ControllerMessage::Ready(None)
        ));
        publishing.store(true, Ordering::Release);
        publisher.join().unwrap();
        let request = || ControllerMessage::Request {
            request_id: ControllerRequestId(0),
            control_group: "arm".into(),
            request: ControllerRequest::Submit {
                command: Box::new(Command::Enable),
                fencing_token: 0,
                trace_context: None,
            },
        };
        server.send(&request()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let admitted = loop {
            if let Some(request) = inbox.next() {
                break request;
            }
            assert!(Instant::now() < deadline, "the request reached the loop");
            thread::sleep(Duration::from_millis(1));
        };
        let mut core = ControlGroupCore::new(crate::control_group::Limits::from(&config), |_| {});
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
        server.send(&request()).unwrap();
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
        let (link, endpoint) = Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let link = Arc::new(link);
        let control_groups = BTreeMap::from([("arm".to_owned(), link.handle())]);
        let (server_socket, controller_socket) = UnixStream::pair().unwrap();
        server_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let instance = ControllerInstanceId([8; 16]);
        let service = thread::spawn(move || {
            serve_controller(
                controller_socket,
                instance,
                &control_groups,
                &AtomicBool::new(false),
            )
        });
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher = publish_feedback(
            Arc::clone(&link),
            Arc::clone(&publishing),
            ControlGroupMode::Disabled,
        );
        let mut server = ControllerTransport::new(server_socket, instance);
        assert!(matches!(
            server.receive().unwrap(),
            ControllerMessage::Ready(None)
        ));
        publishing.store(true, Ordering::Release);
        publisher.join().unwrap();

        server
            .send(&ControllerMessage::Request {
                request_id: ControllerRequestId(0),
                control_group: "arm".into(),
                request: ControllerRequest::Submit {
                    command: Box::new(Command::Enable),
                    fencing_token: 0,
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
        holding_sample.mode = hebbian_contracts::ControlGroupMode::Holding;
        holding_sample.positions = vec![0.0, 0.0];
        holding_sample.hold_pose = Some(holding_sample.positions.clone());
        holding_sample.rest_pose = holding_sample.hold_pose.clone();
        holding_sample.rest_gripper_angle = Some(0.4);
        controller_link.publish_sample(holding_sample);

        let server_handle = server_link.handle();
        let feedback_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let sample = server_handle
                .wait_for_recent_report(Duration::from_millis(10))
                .unwrap();
            if sample.mode == hebbian_contracts::ControlGroupMode::Holding {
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
        let server_motion_authority = Arc::new(MotionAuthority::new());
        server_motion_authority.controller_lost();
        let (server_link, server_control_group) =
            Link::for_server(&config, Arc::clone(&server_motion_authority)).unwrap();
        let server_link = Arc::new(server_link);
        let (controller_link, controller_endpoint) =
            Link::new(&config, Arc::new(MotionAuthority::new())).unwrap();
        let controller_link = Arc::new(controller_link);
        let mut session =
            ServerSession::new(BTreeMap::from([("arm".into(), server_control_group)]));
        let server_links = BTreeMap::from([("arm".into(), Arc::clone(&server_link))]);
        let controller_links = BTreeMap::from([("arm".into(), controller_link.handle())]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let controller_socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_socket, _) = listener.accept().unwrap();
        let disconnect_socket = server_socket.try_clone().unwrap();
        let instance = ControllerInstanceId([9; 16]);
        let callback_motion_authority = Arc::clone(&server_motion_authority);
        let (notify_ready, readiness) = sync_channel(1);
        let server = thread::spawn(move || {
            serve_server_connection(
                server_socket,
                instance,
                &mut session,
                &server_links,
                &AtomicBool::new(false),
                |_| panic!("unexpected startup fault"),
                |ready| {
                    ready.restore_motion_authority(&callback_motion_authority);
                    notify_ready.send(()).unwrap();
                },
                || callback_motion_authority.controller_lost(),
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
        assert!(
            server_motion_authority
                .admit_recovery_approval(&[], || ())
                .is_err()
        );
        let publishing = Arc::new(AtomicBool::new(false));
        let publisher = publish_feedback(
            Arc::clone(&controller_link),
            Arc::clone(&publishing),
            ControlGroupMode::Disabled,
        );
        readiness.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(
            server_motion_authority
                .admit_recovery_approval(&[], || ())
                .is_ok()
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let pending = loop {
            if let Ok(pending) =
                server_link
                    .controller_loop_control_group()
                    .submit(ControllerRequest::Submit {
                        command: Box::new(Command::Enable),
                        fencing_token: 0,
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
        let mut core = ControlGroupCore::new(crate::control_group::Limits::from(&config), |_| {});
        apply_single_request(admitted, &mut core);
        let ControllerAnswer::Submitted(record) = pending.wait().unwrap() else {
            panic!("command was not accepted")
        };
        assert_eq!(record.label, "enable");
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
        assert!(
            server_motion_authority
                .admit_recovery_approval(&[], || ())
                .is_err()
        );
        assert!(
            server_link
                .controller_loop_control_group()
                .submit(ControllerRequest::Submit {
                    command: Box::new(Command::Enable),
                    fencing_token: 0,
                    trace_context: None
                })
                .is_err()
        );
        Arc::try_unwrap(controller_link).ok().unwrap().close();
        Arc::try_unwrap(server_link).ok().unwrap().close();
    }
}
