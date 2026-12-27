use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc::{Receiver, RecvError, Sender};

use hebbian_contracts::{CommandRecord, ControlGroupRecord, RecordedCommand, RejectionReason};

use crate::action_step::ExpectedCommand;
use crate::control_group::Rejection;
use crate::control_group_requests::{
    ControlGroupHandle, ControlGroupInbox, ControlGroupRequest, GroupRequest,
    SingleControlGroupRequest,
};
use crate::controller_transport::{
    ControllerAnswer, ControllerInstanceId, ControllerMessage, ControllerRequest,
    ControllerRequestId,
};

pub struct ServerControlGroup {
    inbox: ControlGroupInbox,
}

impl ServerControlGroup {
    #[cfg(any(test, feature = "host"))]
    pub(crate) fn new(inbox: ControlGroupInbox) -> Self {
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
            ControlGroupRequest::Single(SingleControlGroupRequest::ControlHandoffReadiness {
                reply,
            }) => (
                ControllerRequest::ControlHandoffReadiness,
                PendingServerAnswer(PendingServerAnswerKind::Readiness(reply)),
            ),
            ControlGroupRequest::Single(SingleControlGroupRequest::CancelCommand {
                command_id,
                reply,
            }) => (
                ControllerRequest::CancelCommand { command_id },
                PendingServerAnswer(PendingServerAnswerKind::CancelCommand(reply)),
            ),
            ControlGroupRequest::Single(SingleControlGroupRequest::Submit {
                command,
                fencing_token,
                trace_context,
                reply,
                ..
            }) => (
                ControllerRequest::Submit {
                    command,
                    fencing_token,
                    trace_context,
                },
                PendingServerAnswer(PendingServerAnswerKind::Submit(reply)),
            ),
            ControlGroupRequest::Group(GroupRequest::ActionStep {
                actions,
                fencing_tokens,
                trace_context,
                reply,
                ..
            }) => (
                ControllerRequest::ActionStep {
                    actions,
                    fencing_tokens,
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
    control_groups: BTreeMap<String, ServerControlGroup>,
    active: Option<ActiveServerSession>,
    used_instances: HashSet<ControllerInstanceId>,
}

struct ActiveServerSession {
    instance: ControllerInstanceId,
    next_request: u64,
    pending: HashMap<ControllerRequestId, PendingRequest>,
}

struct PendingRequest {
    control_group: String,
    step_records: Vec<(String, ExpectedCommand)>,
    answer: PendingServerAnswer,
}

// INVARIANT: Validate the whole reply before publishing any records. The
// command ID within a control group identifies one resource's outcome.
fn step_records_match(
    expected: &[(String, ExpectedCommand)],
    records: &[ControlGroupRecord],
) -> bool {
    if records.len() != expected.len() || records.is_empty() {
        return false;
    }
    let grouped = expected.windows(2).any(|pair| pair[0].0 != pair[1].0);
    let synchronized_id = records[0].record.synchronized_move_id();
    let mut command_ids = HashSet::new();
    let mut owner = None;
    for (record, (group, command)) in records.iter().zip(expected) {
        let id = &record.record.command_id;
        if &record.control_group != group || (records.len() > 1 && !command_ids.insert((group, id)))
        {
            return false;
        }
        match (command, &record.record.command) {
            (ExpectedCommand::Move, RecordedCommand::Move { .. }) => {
                if grouped
                    && (synchronized_id.is_none()
                        || record.record.synchronized_move_id() != synchronized_id)
                {
                    return false;
                }
                owner = Some((group, id));
            }
            (ExpectedCommand::PolicyReach, RecordedCommand::PolicyReach { .. }) if !grouped => {}
            (
                ExpectedCommand::Gripper,
                RecordedCommand::Gripper {
                    stream_command_id, ..
                },
            ) => {
                if grouped
                    && (owner.is_none()
                        || stream_command_id.as_ref().map(|id| (group, id)) != owner.take())
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

impl ServerSession {
    #[must_use]
    pub fn new(control_groups: BTreeMap<String, ServerControlGroup>) -> Self {
        for control_group in control_groups.values() {
            control_group.suspend();
        }
        Self {
            control_groups,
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
        for control_group in self.control_groups.values() {
            control_group.resume();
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
        let (control_group, (request, answer)) =
            self.control_groups
                .iter()
                .find_map(|(name, control_group)| {
                    control_group.next_request().map(|request| (name, request))
                })?;
        let request_id = ControllerRequestId(active.next_request);
        active.next_request = active
            .next_request
            .checked_add(1)
            .expect("controller request IDs exhausted");
        let step_records = match &request {
            ControllerRequest::ActionStep { actions, .. } => actions
                .iter()
                .flat_map(|action| {
                    action
                        .expected_commands()
                        .map(move |command| (action.control_group().to_owned(), command))
                })
                .collect(),
            ControllerRequest::ControlHandoffReadiness
            | ControllerRequest::CancelCommand { .. }
            | ControllerRequest::Submit { .. } => Vec::new(),
        };
        active.pending.insert(
            request_id,
            PendingRequest {
                control_group: control_group.clone(),
                step_records,
                answer,
            },
        );
        Some(ControllerMessage::Request {
            request_id,
            control_group: control_group.clone(),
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
            (PendingServerAnswerKind::Submit(_), ControllerAnswer::Submitted(record)) => {
                remember_record(&waiter.control_group, record);
            }
            (PendingServerAnswerKind::ActionStep(_), ControllerAnswer::ActionStep(records))
                if step_records_match(&waiter.step_records, records) =>
            {
                for record in records {
                    remember_record(&record.control_group, &record.record);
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
        for control_group in self.control_groups.values() {
            control_group.suspend();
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
    Submit(crate::control_group_requests::CommandReply<Result<CommandRecord, Rejection>>),
    ActionStep(
        crate::control_group_requests::CommandReply<Result<Vec<ControlGroupRecord>, Rejection>>,
    ),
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
            Self::Submit(reply) => {
                reply.send(Err(refusal));
            }
            Self::ActionStep(reply) => {
                reply.send(Err(refusal));
            }
        }
    }
}

#[derive(Clone)]
pub struct LoopControlGroup {
    handle: ControlGroupHandle,
}

impl LoopControlGroup {
    pub(crate) fn new(handle: ControlGroupHandle) -> Self {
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
                fencing_token,
                trace_context,
            } => self
                .handle
                .submit_unawaited(*command, fencing_token, trace_context)
                .map(PendingLoopAnswerKind::Submit),
            ControllerRequest::ActionStep {
                actions,
                fencing_tokens,
                trace_context,
            } => self
                .handle
                .action_step_unawaited(actions, fencing_tokens, trace_context)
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
    ActionStep(Receiver<Result<Vec<ControlGroupRecord>, Rejection>>),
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
    use crate::control_group_requests::control_group_channel;

    #[test]
    fn paired_outcomes_need_ordered_commands_and_distinct_ids() {
        let expected = [
            ("arm".into(), ExpectedCommand::PolicyReach),
            ("arm".into(), ExpectedCommand::Gripper),
        ];
        let record = |id: &str, command| ControlGroupRecord {
            control_group: "arm".into(),
            record: CommandRecord::new(id.into(), "step", hebbian_contracts::UnixNanos(1), command),
        };
        let reach = record(
            "reach",
            RecordedCommand::PolicyReach {
                goal_pose: hebbian_contracts::CommandPose {
                    position: [0.2, 0.0, 0.2],
                    quaternion: [0.0, 0.0, 0.0, 1.0],
                },
            },
        );
        let jaw = |id| {
            record(
                id,
                RecordedCommand::Gripper {
                    target_angle_radians: 0.5,
                    joint_speed: 1.0,
                    stream_command_id: None,
                },
            )
        };
        assert!(!step_records_match(&expected, &[jaw("jaw"), reach.clone()]));
        assert!(!step_records_match(
            &expected,
            &[reach.clone(), jaw("reach")]
        ));
        assert!(step_records_match(&expected, &[reach, jaw("jaw")]));
    }

    #[test]
    fn a_single_arm_step_delivers_the_controller_refusal_to_its_waiter() {
        let (handle, inbox) = control_group_channel();
        let mut session = ServerSession::new(BTreeMap::from([(
            "arm".into(),
            ServerControlGroup::new(inbox),
        )]));
        let instance = ControllerInstanceId([1; 16]);
        session.activate(instance).unwrap();
        let reply = handle
            .action_step_unawaited(
                vec![crate::action_step::PreparedControlGroupAction::gripper(
                    "arm".into(),
                    crate::action_step::PreparedGripper {
                        angle: hebbian_contracts::JawAngle::try_from(0.5).unwrap(),
                        joint_speed: None,
                    },
                )],
                BTreeMap::from([("arm".into(), 0)]),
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
        assert_eq!(actions[0].control_group(), "arm");
        assert!(session.answer(
            instance,
            request_id,
            ControllerAnswer::Refused {
                reason: RejectionReason::ControlGroupBusy,
                detail: "control group is busy".into(),
            },
            |_, _| panic!("a refusal has no record"),
        ));
        assert_eq!(
            reply.recv().unwrap().unwrap_err().reason,
            RejectionReason::ControlGroupBusy
        );
    }

    #[test]
    fn reconnect_fences_unsent_commands_and_rejects_old_instance_answers() {
        let (handle, inbox) = control_group_channel();
        let mut session = ServerSession::new(BTreeMap::from([(
            "arm".into(),
            ServerControlGroup::new(inbox),
        )]));
        let first = ControllerInstanceId([1; 16]);
        let second = ControllerInstanceId([2; 16]);
        session.activate(first).unwrap();
        let sent = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
        let ControllerMessage::Request { request_id, .. } = session.next_message().unwrap() else {
            panic!("expected a request")
        };
        let unsent = handle.submit_unawaited(Command::Disable, 0, None).unwrap();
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
        assert!(handle.submit_unawaited(Command::Enable, 0, None).is_err());
        assert!(session.activate(first).is_err());
        session.activate(second).unwrap();
        let next = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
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
        let (handle, inbox) = control_group_channel();
        let mut session = ServerSession::new(BTreeMap::from([(
            "arm".into(),
            ServerControlGroup::new(inbox),
        )]));
        let instance = ControllerInstanceId([1; 16]);
        session.activate(instance).unwrap();
        let waiting = handle.submit_unawaited(Command::Enable, 0, None).unwrap();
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
