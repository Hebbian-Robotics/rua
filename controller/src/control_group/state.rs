use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use portable_atomic::AtomicU64;

use super::types::{
    GripperCommand, HeldStreamGoal, Limits, Now, Observation, Poses, PowerState, ReachGoal,
    Rejection, ShutdownState, StreamGoal, SynchronizedMoveMembership, rejection,
};
use hebbian_contracts::{
    CommandRecord, ControlGroupMode, LoggedEvent, RejectionReason, TraceContext,
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ControlGroupTask {
    Enable {
        command_id: hebbian_contracts::CommandId,
    },
    ApproveRecovery {
        command_id: hebbian_contracts::CommandId,
    },
    Release {
        command_id: hebbian_contracts::CommandId,
    },
    Move {
        command_id: hebbian_contracts::CommandId,
        plan: super::AdmittedPlan,
        group: Option<SynchronizedMoveMembership>,
    },
    Reach {
        command_id: hebbian_contracts::CommandId,
        goal: ReachGoal,
    },
    Stream {
        command_id: hebbian_contracts::CommandId,
    },
}

impl ControlGroupTask {
    #[must_use]
    pub(crate) fn command_id(&self) -> &hebbian_contracts::CommandId {
        match self {
            Self::Enable { command_id }
            | Self::ApproveRecovery { command_id }
            | Self::Release { command_id }
            | Self::Move { command_id, .. }
            | Self::Reach { command_id, .. }
            | Self::Stream { command_id } => command_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum CommandState {
    Idle,
    Queued(ControlGroupTask),
    // INVARIANT: The previous motion has been superseded, but the loop still owns it.
    // The replacement can be cancelled before the loop lets go.
    Superseding(Option<ControlGroupTask>),
    Starting(hebbian_contracts::CommandId),
    Executing {
        command_id: hebbian_contracts::CommandId,
        settling: bool,
    },
    Stopping(hebbian_contracts::CommandId),
}

pub struct ControlGroupCore {
    pub(crate) highest_fencing_token: u64,
    pub(crate) continuous_settings: Option<(crate::config::MotionLimits, f64)>,
    pub(crate) group_collision: Option<crate::self_collision::CollisionParticipant>,
    pub(super) limits: Limits,
    pub(super) publish: Box<dyn Fn(LoggedEvent) + Send>,
    pub(super) power: PowerState,
    pub(super) command_state: CommandState,
    pub(super) records: HashMap<hebbian_contracts::CommandId, CommandRecord>,
    pub(super) record_order: VecDeque<hebbian_contracts::CommandId>,
    pub(super) last_finished: Option<hebbian_contracts::CommandId>,
    pub(super) stream: Option<HeldStreamGoal>,
    pub(super) gripper_command: Option<GripperCommand>,
    // INVARIANT: Stop asks the jaw to hold where it is; the loop acts on it once.
    pub(super) gripper_stop_requested: bool,
    pub(super) shutdown: ShutdownState,
    pub(super) trace_context: Option<TraceContext>,
    pub(super) observation: Option<Observation>,
    pub(super) motion_origin: Vec<f64>,
    pub(super) motion_advanced: bool,
    pub(super) segment: Option<String>,
}

pub fn new_identifier() -> String {
    static START_SECONDS: OnceLock<u64> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let start = START_SECONDS.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
    });
    format!("{start:08x}{:08x}", NEXT.fetch_add(1, Ordering::Relaxed))
}

impl ControlGroupCore {
    #[must_use]
    pub fn new(limits: Limits, publish: impl Fn(LoggedEvent) + Send + 'static) -> Self {
        Self {
            highest_fencing_token: 0,
            motion_origin: Vec::with_capacity(limits.joint_bounds.lower().len()),
            motion_advanced: false,
            continuous_settings: None,
            group_collision: None,
            limits,
            publish: Box::new(publish),
            power: PowerState::Disabled,
            command_state: CommandState::Idle,
            records: HashMap::new(),
            record_order: VecDeque::new(),
            last_finished: None,
            stream: None,
            gripper_command: None,
            gripper_stop_requested: false,
            shutdown: ShutdownState::NotRequested,
            trace_context: None,
            observation: None,
            segment: None,
        }
    }

    #[must_use]
    pub fn mode(&self) -> ControlGroupMode {
        self.power.mode()
    }

    #[must_use]
    pub fn fault(&self) -> Option<&str> {
        match &self.power {
            PowerState::Faulted(fault) | PowerState::Disconnected(fault) => Some(&fault.detail),
            PowerState::Disabled
            | PowerState::Holding(_)
            | PowerState::Moving(_)
            | PowerState::Reconnected => None,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.command_state != CommandState::Idle
    }

    pub(super) fn faulted_rejection(&self) -> Rejection {
        if self.mode() == ControlGroupMode::Disconnected {
            return rejection(
                RejectionReason::Faulted,
                format!(
                    "{}; the bus is disconnected and reopened every second, then enable is accepted",
                    self.fault().unwrap_or("The bus stopped answering")
                ),
            );
        }
        rejection(
            RejectionReason::Faulted,
            format!(
                "{}; send clear_fault after inspecting the control group",
                self.fault().unwrap_or("The control group is faulted")
            ),
        )
    }

    pub(super) fn shutting_down() -> Rejection {
        rejection(
            RejectionReason::ControlGroupBusy,
            "The controller is shutting down",
        )
    }

    // ROBOT-SAFETY: A stop record completes at acceptance, before motion or the jaw necessarily reaches its hold target. Handoff must also check physical readiness.
    pub(crate) fn ready_for_control_handoff(&self) -> Result<bool, Rejection> {
        if self.mode().refuses_everything() {
            return Err(self.faulted_rejection());
        }
        if self.shutdown_requested() {
            return Err(Self::shutting_down());
        }
        let waiting_for_gripper_hold = self.mode() == ControlGroupMode::Holding
            && self.limits.gripper.is_some()
            && self.gripper_stop_requested;
        Ok(!self.busy() && !waiting_for_gripper_hold)
    }

    #[must_use]
    pub(crate) fn has_gripper(&self) -> bool {
        self.limits.gripper.is_some()
    }

    #[must_use]
    pub(crate) fn gripper_command_pending(&self) -> bool {
        self.gripper_command.is_some()
    }

    #[must_use]
    pub(crate) fn pending_gripper_target_angle(&self) -> Option<f64> {
        let command = self.gripper_command.as_ref()?;
        if let Some(target) = command.pending_target {
            return Some(target.angle.radians());
        }
        match self.records.get(command.command_id.as_str())?.command {
            hebbian_contracts::RecordedCommand::Gripper {
                target_angle_radians,
                ..
            } => Some(target_angle_radians),
            hebbian_contracts::RecordedCommand::Move { .. }
            | hebbian_contracts::RecordedCommand::PolicyReach { .. }
            | hebbian_contracts::RecordedCommand::JointStream { .. }
            | hebbian_contracts::RecordedCommand::PoseStream { .. }
            | hebbian_contracts::RecordedCommand::Control { .. } => None,
        }
    }

    pub(crate) fn grouped_move_pending(&self) -> bool {
        matches!(
            &self.command_state,
            CommandState::Queued(ControlGroupTask::Move { group: Some(_), .. })
        ) || self
            .active_command_id()
            .and_then(|id| self.record(id))
            .is_some_and(|record| record.synchronized_move_id().is_some())
    }

    pub(crate) fn stationary_clearance_joints(&self, now: Now) -> Option<&[f64]> {
        if !matches!(
            self.mode(),
            ControlGroupMode::Holding | ControlGroupMode::Disabled
        ) || self.busy()
            || self.gripper_command_pending()
            || (self.limits.gripper.is_some() && self.gripper_stop_requested)
            || self.shutdown_requested()
        {
            return None;
        }
        let observed = self.observation.as_ref()?;
        let age = now
            .instant
            .checked_duration_since(observed.sampled_at.instant)?;
        // ROBOT-SAFETY: An absence of recent observations provides no stationary pose.
        (age <= Duration::from_millis(100)
            && observed.fault.is_none()
            && observed.positions.len() == self.limits.joint_bounds.lower().len()
            && observed
                .positions
                .iter()
                .all(|position| position.is_finite()))
        .then_some(observed.positions.as_slice())
    }

    #[must_use]
    pub(crate) fn poses(&self) -> Option<&Poses> {
        match &self.power {
            PowerState::Holding(poses) | PowerState::Moving(poses) => Some(poses),
            PowerState::Disabled
            | PowerState::Faulted(_)
            | PowerState::Disconnected(_)
            | PowerState::Reconnected => None,
        }
    }

    #[must_use]
    pub fn record(&self, command_id: &str) -> Option<&CommandRecord> {
        self.records.get(command_id)
    }

    #[must_use]
    pub(crate) fn active_command_id(&self) -> Option<&str> {
        match &self.command_state {
            CommandState::Starting(id)
            | CommandState::Executing { command_id: id, .. }
            | CommandState::Stopping(id) => Some(id),
            CommandState::Idle | CommandState::Queued(_) | CommandState::Superseding(_) => None,
        }
    }

    #[must_use]
    pub(crate) fn last_finished(&self) -> Option<&CommandRecord> {
        self.last_finished
            .as_ref()
            .and_then(|id| self.records.get(id))
    }

    #[must_use]
    pub(crate) fn finished_group_record(
        &self,
        synchronized_move_id: &str,
    ) -> Option<&CommandRecord> {
        self.records.values().find(|record| {
            record.synchronized_move_id() == Some(synchronized_move_id)
                && record.outcome().is_some()
        })
    }

    #[must_use]
    pub(crate) fn segment(&self) -> Option<&str> {
        self.segment.as_deref()
    }

    pub fn set_trace_context(&mut self, trace_context: Option<TraceContext>) {
        self.trace_context = trace_context;
    }

    #[must_use]
    pub fn shutdown_requested(&self) -> bool {
        self.shutdown != ShutdownState::NotRequested
    }

    #[must_use]
    pub(crate) fn stop_requested(&self) -> bool {
        self.shutdown == ShutdownState::Stopping
            || matches!(self.command_state, CommandState::Stopping(_))
    }

    #[must_use]
    pub(crate) fn shutdown_finished(&self) -> bool {
        self.shutdown_requested()
            && !matches!(
                self.mode(),
                ControlGroupMode::Holding | ControlGroupMode::Moving
            )
            && !self.busy()
    }

    #[must_use]
    pub(crate) fn stream_goal(&self, command_id: &str) -> Option<(&StreamGoal, Instant)> {
        self.stream
            .as_ref()
            .filter(|stream| stream.command_id.as_str() == command_id)
            .map(|stream| (&stream.goal, stream.last_goal_at))
    }
}
