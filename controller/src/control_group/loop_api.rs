use std::time::Instant;

use super::state::{CommandState, ControlGroupCore, ControlGroupTask};
use super::types::{
    ControlGroupFault, GripperTarget, Now, Observation, Poses, PowerState, ShutdownState,
};
use hebbian_contracts::{Checkpoint, CommandOutcome, GripperResult};

#[derive(Clone, Copy)]
enum FaultKind {
    HardFault,
    Disconnected,
}

impl ControlGroupCore {
    pub(crate) fn observe(
        &mut self,
        sampled_at: Now,
        positions: &[f64],
        tool_pose: Option<([f64; 3], [f64; 4])>,
        fault: Option<&str>,
    ) {
        self.motion_advanced |= positions
            .iter()
            .zip(&self.motion_origin)
            .any(|(position, initial)| (position - initial).abs() > 1e-6);
        let Some(observation) = &mut self.observation else {
            self.observation = Some(Observation {
                sampled_at,
                positions: positions.to_vec(),
                tool_pose,
                fault: fault.map(str::to_owned),
            });
            return;
        };
        observation.sampled_at = sampled_at;
        observation.positions.clear();
        observation.positions.extend_from_slice(positions);
        observation.tool_pose = tool_pose;
        match (&mut observation.fault, fault) {
            (Some(held), Some(new)) => {
                held.clear();
                held.push_str(new);
            }
            (held, new) => *held = new.map(str::to_owned),
        }
    }

    pub(crate) fn take_gripper_stop(&mut self) -> bool {
        std::mem::take(&mut self.gripper_stop_requested)
    }

    pub(crate) fn take_gripper_target(
        &mut self,
    ) -> Option<(hebbian_contracts::CommandId, GripperTarget)> {
        let command = self.gripper_command.as_mut()?;
        Some((command.command_id.clone(), command.pending_target.take()?))
    }

    pub(crate) fn finish_gripper(
        &mut self,
        command_id: &str,
        outcome: CommandOutcome,
        detail: Option<String>,
        result: Option<GripperResult>,
        now: Now,
    ) {
        if self
            .gripper_command
            .as_ref()
            .is_some_and(|command| command.command_id.as_str() == command_id)
        {
            self.gripper_command = None;
            self.finish_with_gripper_result(command_id, outcome, detail, result, now);
        }
    }

    // ROBOT-SAFETY: A failed gripper calculation ends its command without inventing a target.
    pub(crate) fn fail_gripper(&mut self, detail: &str, now: Now) {
        if let Some(command) = self.gripper_command.take() {
            if self.grouped_move_pending() {
                self.request_stop();
            }
            self.finish(
                &command.command_id,
                CommandOutcome::Failed,
                Some(detail.to_owned()),
                now,
            );
        }
    }

    pub(crate) fn next_job(&mut self) -> Option<ControlGroupTask> {
        let job = match std::mem::replace(&mut self.command_state, CommandState::Idle) {
            CommandState::Queued(job) => job,
            other @ (CommandState::Idle
            | CommandState::Superseding(_)
            | CommandState::Starting(_)
            | CommandState::Executing { .. }
            | CommandState::Stopping(_)) => {
                self.command_state = other;
                return None;
            }
        };
        let id = job.command_id().to_owned();
        self.motion_origin.clear();
        self.motion_advanced = false;
        self.command_state = CommandState::Starting(id.clone());
        if let Some(record) = self.records.get(id.as_str()).cloned() {
            self.store(record);
        }
        Some(job)
    }

    pub(crate) fn begin_moving(&mut self) {
        if let CommandState::Starting(id) = &self.command_state {
            if let Some(observed) = &self.observation {
                self.motion_origin.extend_from_slice(&observed.positions);
            }
            self.command_state = CommandState::Executing {
                command_id: id.clone(),
                settling: false,
            };
        }
        self.transition_power(|power| match power {
            PowerState::Holding(poses) => PowerState::Moving(poses),
            unchanged @ (PowerState::Moving(_)
            | PowerState::Disabled
            | PowerState::Faulted(_)
            | PowerState::Disconnected(_)
            | PowerState::Reconnected) => unchanged,
        });
    }

    pub(crate) fn set_settling(&mut self, settling: bool) {
        if let CommandState::Executing {
            settling: current, ..
        } = &mut self.command_state
        {
            *current = settling;
        }
    }

    pub(crate) fn take_supersede(&mut self) -> bool {
        if let CommandState::Superseding(queued) = &mut self.command_state {
            self.command_state = queued
                .take()
                .map_or(CommandState::Idle, CommandState::Queued);
            true
        } else {
            false
        }
    }

    pub(crate) fn superseded_motion_ended(&mut self, hold: &[f64]) {
        self.set_hold(hold);
        self.transition_power(|power| match power {
            PowerState::Moving(poses) => PowerState::Holding(poses),
            unchanged @ (PowerState::Holding(_)
            | PowerState::Disabled
            | PowerState::Faulted(_)
            | PowerState::Disconnected(_)
            | PowerState::Reconnected) => unchanged,
        });
    }

    pub(crate) fn set_segment(&mut self, segment: Option<&str>) {
        if self.segment.as_deref() != segment {
            self.segment = segment.map(str::to_owned);
        }
    }

    pub(crate) fn add_checkpoint(&mut self, checkpoint: Checkpoint) {
        let Some(id) = self.active_command_id().map(str::to_owned) else {
            return;
        };
        if let Some(mut record) = self.records.get(id.as_str()).cloned() {
            record.checkpoints.push(checkpoint);
            self.store(record);
        }
    }

    pub fn enabled(&mut self, initial: &[f64], gripper_angle: Option<f64>, now: Now) {
        self.set_power(PowerState::Holding(Poses {
            rest: initial.to_vec(),
            rest_gripper_angle: gripper_angle,
            hold: initial.to_vec(),
        }));
        self.end_active(CommandOutcome::Completed, None, now);
    }

    pub(crate) fn set_hold(&mut self, hold: &[f64]) {
        if let PowerState::Holding(poses) | PowerState::Moving(poses) = &mut self.power {
            poses.hold.clear();
            poses.hold.extend_from_slice(hold);
        }
    }

    pub(crate) fn motion_ended(
        &mut self,
        outcome: CommandOutcome,
        detail: Option<String>,
        hold: &[f64],
        now: Now,
    ) {
        self.set_hold(hold);
        self.transition_power(|power| match power {
            PowerState::Moving(poses) => PowerState::Holding(poses),
            unchanged @ (PowerState::Holding(_)
            | PowerState::Disabled
            | PowerState::Faulted(_)
            | PowerState::Disconnected(_)
            | PowerState::Reconnected) => unchanged,
        });
        // ROBOT-SAFETY: If the settling motion ends abruptly (for example on a soft trip) before
        // taking a queued replacement, finish that replacement as stopped before start rather than
        // clearing command_state and leaving its record pending forever.
        if matches!(self.command_state, CommandState::Superseding(Some(_))) {
            let reason = match &detail {
                Some(reason) => format!("Stopped before start: {reason}"),
                None => "Stopped before start".to_owned(),
            };
            self.cancel_queued(now, &reason);
        }
        self.end_active(outcome, detail, now);
    }

    pub fn released(&mut self, cleanup_errors: &[String], now: Now) {
        if let Some(command) = self.gripper_command.take() {
            self.stop_gripper_command(&command, "The motors were released", now);
        }
        self.set_power(PowerState::Disabled);
        if cleanup_errors.is_empty() {
            self.end_active(CommandOutcome::Completed, None, now);
        } else {
            self.end_active(CommandOutcome::Failed, Some(cleanup_errors.join("; ")), now);
        }
    }

    pub(crate) fn failed(&mut self, detail: &str, now: Now) {
        self.end_active(CommandOutcome::Failed, Some(detail.to_owned()), now);
    }

    pub(crate) fn enter_fault(&mut self, reason: &str, cleanup_errors: &[String], now: Now) {
        self.stop_on_fault(FaultKind::HardFault, reason, cleanup_errors, now);
    }

    // ROBOT-SAFETY: The bus stopped answering; interrupt commands without changing torque.
    pub(crate) fn bus_lost(&mut self, reason: &str, cleanup_errors: &[String], now: Now) {
        self.stop_on_fault(FaultKind::Disconnected, reason, cleanup_errors, now);
    }

    pub(crate) fn bus_reconnected(&mut self) {
        self.set_power(PowerState::Reconnected);
    }

    fn stop_on_fault(
        &mut self,
        kind: FaultKind,
        reason: &str,
        cleanup_errors: &[String],
        now: Now,
    ) {
        self.request_stop();
        self.cancel_queued(
            now,
            match kind {
                FaultKind::HardFault => "Stopped before start because the control group faulted",
                FaultKind::Disconnected => "The bus stopped answering",
            },
        );
        let outcome = match kind {
            FaultKind::HardFault => CommandOutcome::Faulted,
            FaultKind::Disconnected => CommandOutcome::Interrupted,
        };
        if let Some(command) = self.gripper_command.take() {
            self.finish(&command.command_id, outcome, Some(reason.to_owned()), now);
        }
        let detail = std::iter::once(reason.to_owned())
            .chain(cleanup_errors.iter().cloned())
            .collect::<Vec<_>>()
            .join("; ");
        let fault = ControlGroupFault {
            detail: detail.clone(),
            entered_at: now.instant,
        };
        self.set_power(match kind {
            FaultKind::HardFault => PowerState::Faulted(fault),
            FaultKind::Disconnected => PowerState::Disconnected(fault),
        });
        self.end_active(outcome, Some(detail), now);
    }

    pub(super) fn end_active(&mut self, outcome: CommandOutcome, detail: Option<String>, now: Now) {
        if self.grouped_move_pending() {
            self.stop_pending_gripper("The synchronized motion ended", now);
        }
        if let Some(id) = self.active_command_id().map(str::to_owned) {
            self.finish(&id, outcome, detail, now);
        }
        self.command_state = CommandState::Idle;
        self.motion_origin.clear();
        self.motion_advanced = false;
        self.segment = None;
        self.stream = None;
    }

    pub(crate) fn allow_shutdown_return(&mut self) {
        if self.shutdown == ShutdownState::Stopping {
            self.shutdown = ShutdownState::ReturningToRest;
        }
    }

    #[must_use]
    pub(crate) fn stream_timed_out(&self, command_id: &str, now: Instant) -> bool {
        self.stream
            .as_ref()
            .filter(|stream| stream.command_id.as_str() == command_id)
            .is_some_and(|stream| {
                now.duration_since(stream.last_goal_at) > self.limits.live_timeout
            })
    }

    pub(crate) fn stream_finish_requested(&self, command_id: &str) -> bool {
        self.stream.as_ref().is_some_and(|stream| {
            stream.command_id.as_str() == command_id && stream.finish_requested
        })
    }
}
