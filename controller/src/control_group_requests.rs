use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use crate::action_step::PreparedControlGroupAction;
use crate::control_group::{Now, Rejection};
use crate::sync::LockUnpoisoned;
use hebbian_contracts::{
    Command, CommandRecord, ControlGroupRecord, RejectionReason, TraceContext,
};

pub(crate) enum CommandReply<T> {
    Blocking(Sender<T>),
    #[cfg(feature = "host")]
    Async(tokio::sync::oneshot::Sender<T>),
}

impl<T> CommandReply<T> {
    pub(crate) fn send(self, value: T) {
        match self {
            Self::Blocking(sender) => {
                let _ = sender.send(value);
            }
            #[cfg(feature = "host")]
            Self::Async(sender) => {
                let _ = sender.send(value);
            }
        }
    }
}

pub(crate) enum ControlGroupRequest {
    Single(SingleControlGroupRequest),
    Group(GroupRequest),
}

pub(crate) enum SingleControlGroupRequest {
    ControlHandoffReadiness {
        reply: Sender<Result<bool, Rejection>>,
    },
    CancelCommand {
        command_id: hebbian_contracts::CommandId,
        reply: Sender<Result<(), Rejection>>,
    },
    Submit {
        command: Box<Command>,
        fencing_token: u64,
        trace_context: Option<TraceContext>,
        now: Now,
        reply: CommandReply<Result<CommandRecord, Rejection>>,
    },
}

pub(crate) enum GroupRequest {
    ActionStep {
        actions: Vec<PreparedControlGroupAction>,
        fencing_tokens: BTreeMap<String, u64>,
        trace_context: Option<TraceContext>,
        now: Now,
        reply: CommandReply<Result<Vec<ControlGroupRecord>, Rejection>>,
    },
}

#[derive(Clone)]
pub(crate) struct ControlGroupHandle {
    requests: Sender<ControlGroupRequest>,
    available: Arc<Mutex<bool>>,
}

pub(crate) struct ControlGroupInbox {
    requests: Receiver<ControlGroupRequest>,
    available: Arc<Mutex<bool>>,
}

#[must_use]
pub(crate) fn control_group_channel() -> (ControlGroupHandle, ControlGroupInbox) {
    let (requests, received) = channel();
    let available = Arc::new(Mutex::new(true));
    (
        ControlGroupHandle {
            requests,
            available: Arc::clone(&available),
        },
        ControlGroupInbox {
            requests: received,
            available,
        },
    )
}

pub(crate) fn loop_not_running() -> Rejection {
    Rejection {
        reason: RejectionReason::NotEnabled,
        detail: "The control loop is not running".into(),
    }
}

impl ControlGroupHandle {
    fn enqueue(&self, request: ControlGroupRequest) -> Result<(), Rejection> {
        let available = self.available.lock_unpoisoned();
        if !*available {
            return Err(loop_not_running());
        }
        self.requests.send(request).map_err(|_| loop_not_running())
    }

    pub(crate) fn control_handoff_readiness(
        &self,
    ) -> Result<Receiver<Result<bool, Rejection>>, Rejection> {
        let (reply, answer) = channel();
        self.enqueue(ControlGroupRequest::Single(
            SingleControlGroupRequest::ControlHandoffReadiness { reply },
        ))?;
        Ok(answer)
    }

    pub(crate) fn cancel_command(
        &self,
        command_id: hebbian_contracts::CommandId,
    ) -> Result<Receiver<Result<(), Rejection>>, Rejection> {
        let (reply, answer) = channel();
        self.enqueue(ControlGroupRequest::Single(
            SingleControlGroupRequest::CancelCommand { command_id, reply },
        ))?;
        Ok(answer)
    }

    pub(crate) fn submit_unawaited(
        &self,
        command: Command,
        fencing_token: u64,
        trace_context: Option<TraceContext>,
    ) -> Result<Receiver<Result<CommandRecord, Rejection>>, Rejection> {
        let (reply, answer) = channel();
        self.enqueue(ControlGroupRequest::Single(
            SingleControlGroupRequest::Submit {
                command: Box::new(command),
                fencing_token,
                trace_context,
                now: Now::current(),
                reply: CommandReply::Blocking(reply),
            },
        ))?;
        Ok(answer)
    }

    #[cfg(feature = "host")]
    pub(crate) fn submit_async(
        &self,
        command: Command,
        fencing_token: u64,
        trace_context: Option<TraceContext>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<CommandRecord, Rejection>>, Rejection> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.enqueue(ControlGroupRequest::Single(
            SingleControlGroupRequest::Submit {
                command: Box::new(command),
                fencing_token,
                trace_context,
                now: Now::current(),
                reply: CommandReply::Async(reply),
            },
        ))?;
        Ok(answer)
    }

    #[cfg(feature = "host")]
    pub(crate) fn action_step_async(
        &self,
        actions: Vec<PreparedControlGroupAction>,
        fencing_tokens: BTreeMap<String, u64>,
        trace_context: Option<TraceContext>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Vec<ControlGroupRecord>, Rejection>>, Rejection>
    {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.enqueue(ControlGroupRequest::Group(GroupRequest::ActionStep {
            actions,
            fencing_tokens,
            trace_context,
            now: Now::current(),
            reply: CommandReply::Async(reply),
        }))?;
        Ok(answer)
    }

    pub(crate) fn action_step_unawaited(
        &self,
        actions: Vec<PreparedControlGroupAction>,
        fencing_tokens: BTreeMap<String, u64>,
        trace_context: Option<TraceContext>,
    ) -> Result<Receiver<Result<Vec<ControlGroupRecord>, Rejection>>, Rejection> {
        let (reply, answer) = channel();
        self.enqueue(ControlGroupRequest::Group(GroupRequest::ActionStep {
            actions,
            fencing_tokens,
            trace_context,
            now: Now::current(),
            reply: CommandReply::Blocking(reply),
        }))?;
        Ok(answer)
    }
}

impl ControlGroupInbox {
    // INVARIANT: Fence new requests before draining a disconnected controller's queue.
    pub(crate) fn set_available(&self, available: bool) {
        *self.available.lock_unpoisoned() = available;
    }

    pub(crate) fn next(&self) -> Option<ControlGroupRequest> {
        self.requests.try_recv().ok()
    }
}
