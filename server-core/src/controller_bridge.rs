use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc::{Receiver, RecvError, Sender};

use hebbian_contracts::{ArmRecord, CommandRecord, RejectionReason};

use crate::action_step::{PreparedArmAction, SingleCommandRoute};
use crate::arm::Rejection;
use crate::arm_requests::{ArmHandle, ArmInbox, ArmRequest, GroupRequest, SingleArmRequest};
use crate::controller_transport::{
    ControllerAnswer, ControllerInstanceId, ControllerMessage, ControllerRequest,
    ControllerRequestId,
};

pub struct ServerArm {
    inbox: ArmInbox,
}

impl ServerArm {
    #[cfg(any(test, feature = "host"))]
    pub(crate) fn new(inbox: ArmInbox) -> Self {
        Self { inbox }
    }

    // INVARIANT: Stop admitting requests and reject all requests not yet sent to the controller.
    // This fence is atomic with enqueue, so a queued request cannot cross reconnect.
    pub fn suspend(&self) {
        self.inbox.set_available(false);
        while let Some((_, answer)) = self.next_request() {
            answer.answer(ControllerAnswer::Refused {
                reason: RejectionReason::NotEnabled,
                detail: "The controller is unavailable; the command was not sent".into(),
            });
        }
    }

    pub fn resume(&self) {
        self.inbox.set_available(true);
    }

    #[must_use]
    pub fn next_request(&self) -> Option<(ControllerRequest, PendingServerAnswer)> {
        self.inbox.next().map(|request| match request {
            ArmRequest::Single(SingleArmRequest::ControlHandoffReadiness { reply }) => (
                ControllerRequest::ControlHandoffReadiness,
                PendingServerAnswer(PendingServerAnswerKind::Readiness(reply)),
            ),
            ArmRequest::Single(SingleArmRequest::CancelCommand { command_id, reply }) => (
                ControllerRequest::CancelCommand { command_id },
                PendingServerAnswer(PendingServerAnswerKind::CancelCommand(reply)),
            ),
            ArmRequest::Single(SingleArmRequest::Submit {
                command,
                trace_context,
                reply,
                ..
            }) => (
                ControllerRequest::Submit {
                    command: *command,
                    trace_context,
                },
                PendingServerAnswer(PendingServerAnswerKind::Submit(reply)),
            ),
            ArmRequest::Group(GroupRequest::ActionStep {
                actions,
                trace_context,
                reply,
                ..
            }) => (
                ControllerRequest::ActionStep {
                    actions,
                    trace_context,
                },
                PendingServerAnswer(PendingServerAnswerKind::ActionStep(reply)),
            ),
        })
    }
}

const MAXIMUM_IN_FLIGHT_REQUESTS: usize = 128;

// INVARIANT: The server's handoffs persist across controller instances. Only a fresh,
// verified controller may activate them; disconnect fences and drains them.
pub struct ServerSession {
    arms: BTreeMap<String, ServerArm>,
    active: Option<ActiveServerSession>,
    used_instances: HashSet<ControllerInstanceId>,
}

struct ActiveServerSession {
    instance: ControllerInstanceId,
    next_request: u64,
    pending: HashMap<ControllerRequestId, PendingRequest>,
}

struct PendingRequest {
    arms: Vec<String>,
    answer: PendingServerAnswer,
}

impl ServerSession {
    #[must_use]
    pub fn new(arms: BTreeMap<String, ServerArm>) -> Self {
        for arm in arms.values() {
            arm.suspend();
        }
        Self {
            arms,
            active: None,
            used_instances: HashSet::new(),
        }
    }

    pub fn activate(&mut self, instance: ControllerInstanceId) -> Result<(), &'static str> {
        if self.active.is_some() {
            return Err("A controller session is already active");
        }
        if !self.used_instances.insert(instance) {
            return Err("A controller instance cannot be reused");
        }
        self.active = Some(ActiveServerSession {
            instance,
            next_request: 0,
            pending: HashMap::new(),
        });
        for arm in self.arms.values() {
            arm.resume();
        }
        Ok(())
    }

    // CONSTRAINT: Take one request to send. Once taken, losing the connection makes its
    // execution outcome unknown, even if the transport write did not complete.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "A u64 session counter cannot exhaust in practice; wrapping could alias an in-flight request."
    )]
    pub fn next_message(&mut self) -> Option<ControllerMessage> {
        let active = self.active.as_mut()?;
        if active.pending.len() >= MAXIMUM_IN_FLIGHT_REQUESTS {
            return None;
        }
        let (arm, (request, answer)) = self
            .arms
            .iter()
            .find_map(|(name, arm)| arm.next_request().map(|request| (name, request)))?;
        let (request, answer) = match (request, answer.0) {
            (
                ControllerRequest::Submit {
                    command,
                    trace_context,
                },
                PendingServerAnswerKind::Submit(reply),
            ) => match PreparedArmAction::from_single_command(arm.clone(), command) {
                SingleCommandRoute::Prepared(action) => (
                    ControllerRequest::ActionStep {
                        actions: vec![action],
                        trace_context,
                    },
                    PendingServerAnswerKind::SingleAction(reply),
                ),
                SingleCommandRoute::Direct(command) => (
                    ControllerRequest::Submit {
                        command,
                        trace_context,
                    },
                    PendingServerAnswerKind::Submit(reply),
                ),
            },
            (request, answer) => (request, answer),
        };
        let request_id = ControllerRequestId(active.next_request);
        active.next_request = active
            .next_request
            .checked_add(1)
            .expect("controller request IDs exhausted");
        let record_arms = match &request {
            ControllerRequest::ActionStep { actions, .. } => actions
                .iter()
                .flat_map(|action| {
                    std::iter::repeat_n(action.arm().to_owned(), action.record_count())
                })
                .collect(),
            ControllerRequest::ControlHandoffReadiness
            | ControllerRequest::CancelCommand { .. }
            | ControllerRequest::Submit { .. } => vec![arm.clone()],
        };
        active.pending.insert(
            request_id,
            PendingRequest {
                arms: record_arms,
                answer: PendingServerAnswer(answer),
            },
        );
        Some(ControllerMessage::Request {
            request_id,
            arm: arm.clone(),
            request,
        })
    }

    pub fn answer(
        &mut self,
        instance: ControllerInstanceId,
        request_id: ControllerRequestId,
        answer: ControllerAnswer,
        mut remember_record: impl FnMut(&str, &CommandRecord),
    ) -> bool {
        let Some(waiter) = self
            .active
            .as_mut()
            .filter(|active| active.instance == instance)
            .and_then(|active| active.pending.remove(&request_id))
        else {
            return false;
        };
        match (&waiter.answer.0, &answer) {
            (PendingServerAnswerKind::Submit(_), ControllerAnswer::Submitted(record))
                if waiter.arms.len() == 1 =>
            {
                remember_record(&waiter.arms[0], record);
            }
            (
                PendingServerAnswerKind::ActionStep(_) | PendingServerAnswerKind::SingleAction(_),
                ControllerAnswer::ActionStep(records),
            ) if records.len() == waiter.arms.len()
                && records
                    .iter()
                    .zip(&waiter.arms)
                    .all(|(record, arm)| &record.arm == arm) =>
            {
                for record in records {
                    remember_record(&record.arm, &record.record);
                }
            }
            (
                PendingServerAnswerKind::Readiness(_),
                ControllerAnswer::ControlHandoffReadiness(_),
            )
            | (PendingServerAnswerKind::CancelCommand(_), ControllerAnswer::CancelledCommand)
            | (_, ControllerAnswer::Refused { .. }) => {}
            _ => return false,
        }
        waiter.answer.answer(answer);
        true
    }

    pub(crate) fn suspend(&self) {
        for arm in self.arms.values() {
            arm.suspend();
        }
    }

    pub fn disconnect(&mut self) {
        self.suspend();
        // INVARIANT: Dropping in-flight reply senders leaves admission unknown.
        self.active = None;
    }
}

impl Drop for ServerSession {
    fn drop(&mut self) {
        self.disconnect();
    }
}

pub struct PendingServerAnswer(PendingServerAnswerKind);

enum PendingServerAnswerKind {
    Readiness(Sender<Result<bool, Rejection>>),
    CancelCommand(Sender<Result<(), Rejection>>),
    Submit(crate::arm_requests::CommandReply<Result<CommandRecord, Rejection>>),
    SingleAction(crate::arm_requests::CommandReply<Result<CommandRecord, Rejection>>),
    ActionStep(crate::arm_requests::CommandReply<Result<Vec<ArmRecord>, Rejection>>),
}

impl PendingServerAnswer {
    // INVARIANT: Deliver an answer to the waiting server request. An answer of the wrong
    // kind is refused instead of being attributed to a different operation.
    pub fn answer(self, answer: ControllerAnswer) {
        let refusal = |reason, detail| Rejection { reason, detail };
        match (self.0, answer) {
            (
                PendingServerAnswerKind::Readiness(reply),
                ControllerAnswer::ControlHandoffReadiness(ready),
            ) => {
                let _ = reply.send(Ok(ready));
            }
            (PendingServerAnswerKind::CancelCommand(reply), ControllerAnswer::CancelledCommand) => {
                let _ = reply.send(Ok(()));
            }
            (PendingServerAnswerKind::Submit(reply), ControllerAnswer::Submitted(record)) => {
                reply.send(Ok(*record));
            }
            (PendingServerAnswerKind::ActionStep(reply), ControllerAnswer::ActionStep(records)) => {
                reply.send(Ok(records));
            }
            (
                PendingServerAnswerKind::SingleAction(reply),
                ControllerAnswer::ActionStep(records),
            ) => {
                let mut records = records.into_iter();
                let record = match (records.next(), records.next()) {
                    (Some(record), None) => Ok(record.record),
                    _ => Err(refusal(
                        RejectionReason::Malformed,
                        "Expected one command record".into(),
                    )),
                };
                reply.send(record);
            }
            (pending, ControllerAnswer::Refused { reason, detail }) => {
                pending.refuse(refusal(reason, detail));
            }
            (pending, _) => pending.refuse(refusal(
                RejectionReason::Malformed,
                "Controller answered with the wrong outcome type".into(),
            )),
        }
    }
}

impl PendingServerAnswerKind {
    fn refuse(self, refusal: Rejection) {
        match self {
            Self::Readiness(reply) => {
                let _ = reply.send(Err(refusal));
            }
            Self::CancelCommand(reply) => {
                let _ = reply.send(Err(refusal));
            }
            Self::Submit(reply) | Self::SingleAction(reply) => {
                reply.send(Err(refusal));
            }
            Self::ActionStep(reply) => {
                reply.send(Err(refusal));
            }
        }
    }
}

#[derive(Clone)]
pub struct LoopArm {
    handle: ArmHandle,
}

impl LoopArm {
    pub(crate) fn new(handle: ArmHandle) -> Self {
        Self { handle }
    }

    // CONSTRAINT: Wait for transport replies off the control loop; that loop must never block on the reply channel.
    pub fn submit(
        &self,
        request: ControllerRequest,
    ) -> Result<PendingLoopAnswer, ControllerAnswer> {
        let pending = match request {
            ControllerRequest::ControlHandoffReadiness => self
                .handle
                .control_handoff_readiness()
                .map(PendingLoopAnswerKind::Readiness),
            ControllerRequest::CancelCommand { command_id } => self
                .handle
                .cancel_command(command_id)
                .map(PendingLoopAnswerKind::CancelCommand),
            ControllerRequest::Submit {
                command,
                trace_context,
            } => self
                .handle
                .submit_unawaited(command, trace_context)
                .map(PendingLoopAnswerKind::Submit),
            ControllerRequest::ActionStep {
                actions,
                trace_context,
            } => self
                .handle
                .action_step_unawaited(actions, trace_context)
                .map(PendingLoopAnswerKind::ActionStep),
        };
        pending
            .map(PendingLoopAnswer)
            .map_err(|rejection| ControllerAnswer::Refused {
                reason: rejection.reason,
                detail: rejection.detail,
            })
    }
}

pub struct PendingLoopAnswer(PendingLoopAnswerKind);

enum PendingLoopAnswerKind {
    Readiness(Receiver<Result<bool, Rejection>>),
    CancelCommand(Receiver<Result<(), Rejection>>),
    Submit(Receiver<Result<CommandRecord, Rejection>>),
    ActionStep(Receiver<Result<Vec<ArmRecord>, Rejection>>),
}

impl PendingLoopAnswer {
    pub fn wait(self) -> Result<ControllerAnswer, RecvError> {
        fn convert<T>(
            result: Result<Result<T, Rejection>, RecvError>,
            accepted: impl FnOnce(T) -> ControllerAnswer,
        ) -> Result<ControllerAnswer, RecvError> {
            Ok(match result? {
                Ok(value) => accepted(value),
                Err(rejection) => ControllerAnswer::Refused {
                    reason: rejection.reason,
                    detail: rejection.detail,
                },
            })
        }
        match self.0 {
            PendingLoopAnswerKind::Readiness(receiver) => {
                convert(receiver.recv(), ControllerAnswer::ControlHandoffReadiness)
            }
            PendingLoopAnswerKind::CancelCommand(receiver) => {
                convert(receiver.recv(), |()| ControllerAnswer::CancelledCommand)
            }
            PendingLoopAnswerKind::Submit(receiver) => convert(receiver.recv(), |record| {
                ControllerAnswer::Submitted(Box::new(record))
            }),
            PendingLoopAnswerKind::ActionStep(receiver) => {
                convert(receiver.recv(), ControllerAnswer::ActionStep)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use hebbian_contracts::Command;

    use super::*;
    use crate::arm::ArmCore;
    use crate::arm_requests::arm_channel;
    use crate::config::{ControllerConfig, TEST_CONFIG};
    use crate::control_loop::apply_single_request;

    #[test]
    fn an_admitted_command_reaches_the_loop_and_its_record_returns_to_the_server() {
        let (server_handle, server_inbox) = arm_channel();
        let (_recycle_samples, returned_samples) = std::sync::mpsc::channel();
        let (loop_arm, endpoint) = crate::controller_endpoint::ControllerEndpoint::channel(
            returned_samples,
            |_| {},
            |_| {},
        );
        let server_arm = ServerArm::new(server_inbox);
        let waiting = server_handle
            .submit_unawaited(Command::Enable, None)
            .unwrap();
        let (request, server_answer) = server_arm.next_request().unwrap();
        let loop_answer = loop_arm.submit(request).unwrap();
        let config = ControllerConfig::parse(TEST_CONFIG).unwrap();
        let mut core = ArmCore::new(crate::arm::Limits::from(&config), |_| {});
        apply_single_request(endpoint.inbox.next().unwrap(), &mut core);
        server_answer.answer(loop_answer.wait().unwrap());
        assert_eq!(waiting.recv().unwrap().unwrap().label, "enable");
    }

    #[test]
    fn losing_a_controller_wakes_the_waiter_without_accepting_a_command() {
        let (server_handle, server_inbox) = arm_channel();
        let server_arm = ServerArm::new(server_inbox);
        let waiting = server_handle
            .submit_unawaited(Command::Enable, None)
            .unwrap();
        let (_, pending_answer) = server_arm.next_request().unwrap();
        drop(pending_answer);
        assert!(waiting.recv().is_err());
    }

    #[test]
    fn a_disconnected_controller_rejects_queued_and_new_commands_before_reconnect() {
        let (server_handle, server_inbox) = arm_channel();
        let server_arm = ServerArm::new(server_inbox);
        let queued = server_handle
            .submit_unawaited(Command::Enable, None)
            .unwrap();
        server_arm.suspend();
        assert!(queued.recv().unwrap().is_err());
        assert!(
            server_handle
                .submit_unawaited(Command::Enable, None)
                .is_err()
        );
        server_arm.resume();
        assert!(server_arm.next_request().is_none());
        assert!(
            server_handle
                .submit_unawaited(Command::Enable, None)
                .is_ok()
        );
    }

    #[test]
    fn a_single_gripper_target_crosses_the_controller_boundary_as_an_action_step() {
        let (handle, inbox) = arm_channel();
        let mut session =
            ServerSession::new(BTreeMap::from([("arm".into(), ServerArm::new(inbox))]));
        let instance = ControllerInstanceId([1; 16]);
        session.activate(instance).unwrap();
        let reply = handle
            .submit_unawaited(
                Command::SetGripper {
                    angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
                    joint_speed: None,
                },
                None,
            )
            .unwrap();
        let ControllerMessage::Request {
            request_id,
            request: ControllerRequest::ActionStep { actions, .. },
            ..
        } = session.next_message().unwrap()
        else {
            panic!("expected one prepared action step")
        };
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].arm(), "arm");
        assert!(session.answer(
            instance,
            request_id,
            ControllerAnswer::Refused {
                reason: RejectionReason::ArmBusy,
                detail: "arm is busy".into(),
            },
            |_, _| panic!("a refusal has no record"),
        ));
        assert_eq!(
            reply.recv().unwrap().unwrap_err().reason,
            RejectionReason::ArmBusy
        );
    }

    #[test]
    fn reconnect_fences_unsent_commands_and_rejects_old_instance_answers() {
        let (handle, inbox) = arm_channel();
        let mut session =
            ServerSession::new(BTreeMap::from([("arm".into(), ServerArm::new(inbox))]));
        let first = ControllerInstanceId([1; 16]);
        let second = ControllerInstanceId([2; 16]);
        session.activate(first).unwrap();
        let sent = handle.submit_unawaited(Command::Enable, None).unwrap();
        let ControllerMessage::Request { request_id, .. } = session.next_message().unwrap() else {
            panic!("expected a request")
        };
        let unsent = handle.submit_unawaited(Command::Disable, None).unwrap();
        session.disconnect();
        assert!(sent.recv().is_err());
        assert!(
            unsent
                .recv()
                .unwrap()
                .unwrap_err()
                .detail
                .contains("not sent")
        );
        assert!(handle.submit_unawaited(Command::Enable, None).is_err());
        assert!(session.activate(first).is_err());
        session.activate(second).unwrap();
        let next = handle.submit_unawaited(Command::Enable, None).unwrap();
        let ControllerMessage::Request {
            request_id: next_id,
            ..
        } = session.next_message().unwrap()
        else {
            panic!("expected a request")
        };
        assert_eq!(request_id, next_id);
        assert!(!session.answer(
            first,
            request_id,
            ControllerAnswer::ControlHandoffReadiness(true),
            |_, _| {}
        ));
        assert!(next.try_recv().is_err());
        session.disconnect();
        assert!(next.recv().is_err());
    }

    #[test]
    fn an_invalid_answer_does_not_record_a_refusal_for_an_in_flight_command() {
        let (handle, inbox) = arm_channel();
        let mut session =
            ServerSession::new(BTreeMap::from([("arm".into(), ServerArm::new(inbox))]));
        let instance = ControllerInstanceId([1; 16]);
        session.activate(instance).unwrap();
        let waiting = handle.submit_unawaited(Command::Enable, None).unwrap();
        let ControllerMessage::Request { request_id, .. } = session.next_message().unwrap() else {
            panic!("expected a request");
        };
        assert!(!session.answer(
            instance,
            request_id,
            ControllerAnswer::ControlHandoffReadiness(true),
            |_, _| panic!("an invalid answer has no records"),
        ));
        assert!(waiting.recv().is_err());
    }
}
