use super::motion_admission::{
    AdmittedPlan, MotionScope, MoveDecision, MoveDisposition, gripper_target,
};
use super::state::{CommandState, ControlGroupCore, ControlGroupTask, new_identifier};
use super::types::{
    GripperCommand, GripperTarget, HeldStreamGoal, Now, PowerState, ReachGoal, Rejection,
    ShortOfTarget, ShutdownState, StreamGoal, SynchronizedMoveMembership, rejection,
};
use crate::corner_path::ValidatedPlan;
use crate::motion_values::JointSpeed;
use hebbian_contracts::{
    Achieved, Command, CommandCompletion, CommandOutcome, CommandPhase, CommandPose, CommandRecord,
    ControlAction, ControlGroupMode, CornerPlan, GripperResult, KnownCommandOutcome, LoggedEvent,
    NotStartedOutcome, PoseOrientation, RecordedCommand, RejectionReason, Segment,
};
use hebbian_contracts::{JawAngle, LiveTarget};
use hebbian_robot_geometry::orientation::{
    from_xyzw, orientation_summary, pose_orientation_quaternion,
};

pub(super) const RETAINED_RECORDS: usize = 200;
// ROBOT-SAFETY: A fault is cleared only on feedback this fresh, taken after the fault.
const FAULT_RECOVERY_FEEDBACK_MAX_AGE_SECONDS: f64 = 1.0;

// WHY: Joint errors alone do not tell a model why a move stalled or where to aim next;
// where the tool rests does. A limited move's segment claims no target position, so the
// distance left is given only when there is one. Each joint's error stays in `achieved`.
fn stopped_short_summary(achieved: &Achieved) -> Option<String> {
    let [x, y, z] = achieved.position?.map(|meters| meters * 1000.0);
    let shortfall = achieved
        .position_error_meters
        .map_or(String::new(), |meters| {
            format!(" {:.1} mm", meters * 1000.0)
        });
    Some(format!(
        "Stopped{shortfall} short of the target and no longer closing on it, with the tool at \
         [{x:.1}, {y:.1}, {z:.1}] mm; something is likely in the way, such as the table or \
         an object"
    ))
}

impl ControlGroupCore {
    pub(super) fn mode_rejection(&self) -> Option<Rejection> {
        if self.shutdown_requested() {
            return Some(Self::shutting_down());
        }
        if self.mode().refuses_everything() {
            return Some(self.faulted_rejection());
        }
        if self.busy() || self.mode() == ControlGroupMode::Moving {
            return Some(rejection(
                RejectionReason::ControlGroupBusy,
                "Another command is active; send stop first",
            ));
        }
        if self.mode() != ControlGroupMode::Holding {
            return Some(rejection(
                RejectionReason::NotEnabled,
                "The control group is disabled; send enable, then repeat the command",
            ));
        }
        None
    }

    pub(super) fn new_record(
        &self,
        label: &str,
        command: RecordedCommand,
        now: Now,
    ) -> CommandRecord {
        let mut record = CommandRecord::new(new_identifier().into(), label, now.unix_nano, command);
        record.trace_context.clone_from(&self.trace_context);
        record
    }

    pub(super) fn store(&mut self, record: CommandRecord) {
        let id = record.command_id.clone();
        if self.records.insert(id.clone(), record.clone()).is_none() {
            self.record_order.push_back(id.clone());
            while self.record_order.len() > RETAINED_RECORDS {
                let Some(completed) = self.record_order.iter().position(|id| {
                    self.records
                        .get(id)
                        .is_some_and(|record| !record.is_pending())
                }) else {
                    break;
                };
                if let Some(oldest) = self.record_order.remove(completed) {
                    self.records.remove(&oldest);
                }
            }
        }
        if !record.is_pending() {
            self.last_finished = Some(id);
        }
        (self.publish)(LoggedEvent::record(record));
    }

    pub(super) fn set_power(&mut self, power: PowerState) {
        self.transition_power(|_| power);
    }

    pub(super) fn transition_power(&mut self, transition: impl FnOnce(PowerState) -> PowerState) {
        let old_mode = self.mode();
        let previous = std::mem::replace(&mut self.power, PowerState::Disabled);
        self.power = transition(previous);
        let mode = self.mode();
        if old_mode != mode {
            (self.publish)(LoggedEvent::mode(mode, self.fault().map(str::to_owned)));
        }
    }

    pub(super) fn finish(
        &mut self,
        command_id: &str,
        outcome: CommandOutcome,
        detail: Option<String>,
        now: Now,
    ) {
        self.finish_with_gripper_result(command_id, outcome, detail, None, now);
    }

    pub(super) fn finish_with_gripper_result(
        &mut self,
        command_id: &str,
        outcome: CommandOutcome,
        detail: Option<String>,
        gripper: Option<GripperResult>,
        now: Now,
    ) {
        let Some(mut record) = self.records.get(command_id).cloned() else {
            return;
        };
        record.phase = match outcome.known() {
            None => CommandPhase::OutcomeUnknown {
                finished_unix_nano: now.unix_nano,
                detail,
            },
            Some(KnownCommandOutcome::Failed)
                if !self.motion_advanced
                    && matches!(
                        record.command,
                        RecordedCommand::Move { .. }
                            | RecordedCommand::PolicyReach { .. }
                            | RecordedCommand::JointStream { .. }
                            | RecordedCommand::PoseStream { .. }
                    ) =>
            {
                CommandPhase::NotStarted {
                    finished_unix_nano: now.unix_nano,
                    outcome: NotStartedOutcome::Failed,
                    detail,
                }
            }
            Some(outcome) => {
                let achieved = self.achieved(&record);
                let detail = if outcome == KnownCommandOutcome::StoppedShort {
                    achieved.as_ref().and_then(stopped_short_summary).or(detail)
                } else {
                    detail
                };
                CommandPhase::Finished {
                    completion: CommandCompletion {
                        finished_unix_nano: now.unix_nano,
                        outcome,
                        detail,
                        gripper,
                    },
                    achieved: achieved.map(Box::new),
                }
            }
        };
        self.store(record);
    }

    fn stop_before_start(&mut self, command_id: &str, detail: &str, now: Now) {
        if let Some(mut record) = self.records.get(command_id).cloned() {
            record.phase = CommandPhase::NotStarted {
                finished_unix_nano: now.unix_nano,
                outcome: NotStartedOutcome::Stopped,
                detail: Some(detail.to_owned()),
            };
            self.store(record);
        }
    }

    pub(crate) fn stop_pending_gripper(&mut self, detail: &str, now: Now) {
        if let Some(command) = self.gripper_command.take() {
            self.gripper_stop_requested = true;
            self.stop_gripper_command(&command, detail, now);
        }
    }

    pub(super) fn stop_gripper_command(
        &mut self,
        command: &GripperCommand,
        detail: &str,
        now: Now,
    ) {
        if command.pending_target.is_some() {
            self.stop_before_start(&command.command_id, detail, now);
        } else {
            self.finish(
                &command.command_id,
                CommandOutcome::Stopped,
                Some(detail.to_owned()),
                now,
            );
        }
    }

    pub(super) fn achieved(&self, record: &CommandRecord) -> Option<Achieved> {
        let observed = self.observation.as_ref()?;
        let joints = observed.positions.clone();
        let (position, quaternion) = observed
            .tool_pose
            .map_or((None, None), |(position, quaternion)| {
                (Some(position), Some(quaternion))
            });
        Some(Achieved {
            sampled_at: std::time::Duration::from_nanos(observed.sampled_at.unix_nano.0)
                .as_secs_f64(),
            joint_error_radians: record.destination_joints().map(|target| {
                joints
                    .iter()
                    .zip(target)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0, f64::max)
            }),
            joint_errors_radians: record.destination_joints().map(|target| {
                joints
                    .iter()
                    .zip(target)
                    .map(|(a, b)| (a - b).abs())
                    .collect()
            }),
            position_error_meters: position.zip(record.destination_position()).map(|(a, b)| {
                a.iter()
                    .zip(&b)
                    .map(|(x, y)| (x - y) * (x - y))
                    .sum::<f64>()
                    .sqrt()
            }),
            orientation_error_radians: quaternion.zip(record.destination_quaternion()).map(
                |(a, b)| {
                    let dot: f64 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
                    2.0 * dot.abs().min(1.0).acos()
                },
            ),
            orientation: quaternion
                .zip(self.limits.jaw_closing_axis)
                .map(|(quaternion, axis)| {
                    let target = record.destination_quaternion().map(from_xyzw);
                    orientation_summary(&from_xyzw(quaternion), axis, target.as_ref())
                }),
            joints,
            position,
            quaternion,
        })
    }

    pub(crate) fn submit(
        &mut self,
        command: Command,
        now: Now,
    ) -> Result<CommandRecord, Rejection> {
        if self.shutdown_requested() && !matches!(command, Command::Shutdown | Command::Stop) {
            return Err(Self::shutting_down());
        }
        match command {
            Command::Stop => Ok(self.submit_stop(now)),
            Command::ClearFault => self.submit_clear_fault(now),
            Command::Shutdown => Ok(self.submit_shutdown(now)),
            Command::Enable => self.submit_enable(now),
            Command::ApproveRecovery => self.submit_recovery_approval(now),
            Command::Disable => self.submit_disable(now),
            Command::Move {
                label,
                plan,
                joint_speed,
                path_limited,
                pose_limited,
            } => {
                let short = ShortOfTarget {
                    path_limited,
                    pose_limited,
                };
                self.submit_move(&label, plan, joint_speed, short, None, now)
            }
            Command::StartLiveMotion {
                target,
                joint_speed,
            } => {
                let (goal, gripper) = self.live_target(target, joint_speed)?;
                if let Some(refused) = self.mode_rejection() {
                    return Err(refused);
                }
                let record = self.new_record(goal.label(), goal.recorded(), now);
                self.enqueue(
                    &record,
                    ControlGroupTask::Stream {
                        command_id: record.command_id.clone(),
                    },
                    false,
                );
                self.install_live_target(&record, goal, gripper, 0, now);
                Ok(record)
            }
            Command::UpdateLiveMotion {
                command_id,
                sequence,
                target,
            } => self.update_live_motion(&command_id, sequence, target, now),
            Command::FinishLiveMotion { command_id } => {
                let id = command_id.as_str();
                let stream = self
                    .stream
                    .as_mut()
                    .filter(|stream| stream.command_id.as_str() == id)
                    .ok_or_else(|| rejection(RejectionReason::StreamEnded, "Stream has ended"))?;
                stream.finish_requested = true;
                Ok(self.records[id].clone())
            }
            Command::ReachPose {
                label,
                position,
                orientation,
            } => self.submit_reach(&label, position, orientation, now),
            Command::SetGripper { angle, joint_speed } => {
                self.submit_gripper(angle, joint_speed, now)
            }
        }
    }

    pub(super) fn enqueue(
        &mut self,
        record: &CommandRecord,
        job: ControlGroupTask,
        replacing: bool,
    ) {
        self.command_state = if replacing {
            CommandState::Superseding(Some(job))
        } else {
            CommandState::Queued(job)
        };
        self.store(record.clone());
    }

    pub(super) fn submit_enable(&mut self, now: Now) -> Result<CommandRecord, Rejection> {
        if self.mode().refuses_everything() {
            return Err(self.faulted_rejection());
        }
        if !self.mode().accepts_enable() || self.busy() {
            return Err(rejection(
                RejectionReason::ControlGroupBusy,
                if self.busy() {
                    "Another command is active; wait for it to finish"
                } else {
                    "The control group is already enabled"
                },
            ));
        }
        let record = self.new_record(
            "enable",
            RecordedCommand::Control {
                action: ControlAction::Enable,
            },
            now,
        );
        self.enqueue(
            &record,
            ControlGroupTask::Enable {
                command_id: record.command_id.clone(),
            },
            false,
        );
        Ok(record)
    }

    fn submit_recovery_approval(&mut self, now: Now) -> Result<CommandRecord, Rejection> {
        if self.mode() != ControlGroupMode::Disconnected || self.busy() {
            return Err(rejection(
                RejectionReason::ControlGroupBusy,
                "The control group is not waiting for recovery approval",
            ));
        }
        let record = self.new_record(
            "approve_recovery",
            RecordedCommand::Control {
                action: ControlAction::ApproveRecovery,
            },
            now,
        );
        self.enqueue(
            &record,
            ControlGroupTask::ApproveRecovery {
                command_id: record.command_id.clone(),
            },
            false,
        );
        Ok(record)
    }

    pub(super) fn submit_disable(&mut self, now: Now) -> Result<CommandRecord, Rejection> {
        if let Some(refused) = self.mode_rejection() {
            return Err(refused);
        }
        let record = self.new_record(
            "release",
            RecordedCommand::Control {
                action: ControlAction::Disable,
            },
            now,
        );
        self.enqueue(
            &record,
            ControlGroupTask::Release {
                command_id: record.command_id.clone(),
            },
            false,
        );
        Ok(record)
    }

    pub(super) fn submit_stop(&mut self, now: Now) -> CommandRecord {
        self.request_stop();
        self.cancel_queued(now, "Stopped before start");
        // INVARIANT: A queued stream was just dropped; a running one ends with the motion.
        if self.active_command_id().is_none() {
            self.stream = None;
        }
        // INVARIANT: Stop includes the jaw: it must not keep moving toward its old target.
        self.gripper_stop_requested = true;
        self.stop_pending_gripper("Stopped and holding", now);
        let record = self.new_record(
            "stop",
            RecordedCommand::Control {
                action: ControlAction::Stop,
            },
            now,
        );
        let id = record.command_id.clone();
        self.store(record);
        self.finish(&id, CommandOutcome::Completed, None, now);
        self.records[&id].clone()
    }

    pub(crate) fn cancel_command(&mut self, command_id: &str, now: Now) {
        let cancels_group_jaw = self.grouped_move_pending()
            && self
                .gripper_command
                .as_ref()
                .is_some_and(|command| command.command_id.as_str() == command_id);
        if cancels_group_jaw || self.active_command_id() == Some(command_id) {
            self.request_stop();
        }
        if cancels_group_jaw
            || matches!(
                &self.command_state,
                CommandState::Queued(job) | CommandState::Superseding(Some(job))
                    if job.command_id().as_str() == command_id
            )
        {
            self.cancel_queued(now, "Cancelled before start");
        }
        if self.gripper_command.as_ref().is_some_and(|command| {
            command.command_id.as_str() == command_id
                || command.stream_id.as_deref() == Some(command_id)
        }) {
            self.stop_pending_gripper("Cancelled and holding", now);
        }
    }

    pub(super) fn request_stop(&mut self) {
        if let CommandState::Starting(id) | CommandState::Executing { command_id: id, .. } =
            &self.command_state
            && self.records.get(id).is_some_and(|record| {
                !matches!(
                    record.command,
                    RecordedCommand::Control {
                        action: ControlAction::Enable | ControlAction::Disable
                    }
                )
            })
        {
            self.command_state = CommandState::Stopping(id.clone());
        }
    }

    pub(super) fn cancel_queued(&mut self, now: Now, detail: &str) {
        let queued = match std::mem::replace(&mut self.command_state, CommandState::Idle) {
            CommandState::Queued(job) => Some(job),
            CommandState::Superseding(job) => {
                self.command_state = CommandState::Superseding(None);
                job
            }
            other @ (CommandState::Idle
            | CommandState::Starting(_)
            | CommandState::Executing { .. }
            | CommandState::Stopping(_)) => {
                self.command_state = other;
                None
            }
        };
        if let Some(job) = queued {
            if matches!(&job, ControlGroupTask::Move { group: Some(_), .. }) {
                self.stop_pending_gripper(detail, now);
            }
            let id = job.command_id().to_owned();
            self.stop_before_start(&id, detail, now);
            if self
                .stream
                .as_ref()
                .is_some_and(|stream| stream.command_id == id)
            {
                self.stream = None;
            }
        }
    }

    pub(super) fn submit_clear_fault(&mut self, now: Now) -> Result<CommandRecord, Rejection> {
        if self.mode() == ControlGroupMode::Disconnected {
            return Err(self.faulted_rejection());
        }
        if self.mode() == ControlGroupMode::Faulted {
            let fresh = self.observation.as_ref().is_some_and(|observed| {
                matches!(&self.power, PowerState::Faulted(fault) if observed.sampled_at.instant > fault.entered_at)
                    && now.instant.checked_duration_since(observed.sampled_at.instant)
                        .is_some_and(|age| age.as_secs_f64() <= FAULT_RECOVERY_FEEDBACK_MAX_AGE_SECONDS)
            });
            if !fresh {
                return Err(rejection(
                    RejectionReason::Faulted,
                    "No recent motor feedback since the fault. Check the control group's power and USB connection. Restart the motor controller if feedback does not return.",
                ));
            }
            if let Some(observed) = &self.observation
                && let Some(fault) = &observed.fault
            {
                return Err(rejection(
                    RejectionReason::Faulted,
                    format!("Motors are not all healthy and disabled: {fault}"),
                ));
            }
            self.set_power(PowerState::Disabled);
        }
        let record = self.new_record(
            "clear_fault",
            RecordedCommand::Control {
                action: ControlAction::ClearFault,
            },
            now,
        );
        let id = record.command_id.clone();
        self.store(record);
        self.finish(&id, CommandOutcome::Completed, None, now);
        Ok(self.records[&id].clone())
    }

    pub(super) fn submit_shutdown(&mut self, now: Now) -> CommandRecord {
        if !self.shutdown_requested() {
            self.shutdown = ShutdownState::Stopping;
            self.request_stop();
            self.cancel_queued(now, "Stopped before start");
            if self.active_command_id().is_none() {
                self.stream = None;
            }
        }
        let record = self.new_record(
            "shutdown",
            RecordedCommand::Control {
                action: ControlAction::Shutdown,
            },
            now,
        );
        let id = record.command_id.clone();
        self.store(record);
        self.finish(&id, CommandOutcome::Completed, None, now);
        self.records[&id].clone()
    }

    pub(crate) fn shutdown_return_plan(
        &self,
        home_target: Vec<f64>,
    ) -> anyhow::Result<AdmittedPlan> {
        anyhow::ensure!(
            self.shutdown == ShutdownState::ReturningToRest,
            "The control group is not returning to rest for shutdown"
        );
        let poses = self.poses().ok_or_else(|| anyhow::anyhow!("Not holding"))?;
        let plan = CornerPlan {
            segments: vec![Segment {
                initial_gripper_angle: None,
                final_gripper_angle: None,
                pass_through: None,
                label: "return_to_rest".into(),
                corners: vec![poses.hold.clone(), home_target],
                minimum_duration_seconds: None,
                destination_position: None,
                destination_quaternion: None,
            }],
            peak_speed: self.limits.default_joint_speed,
            trajectory_limits: None,
        };
        let plan = ValidatedPlan::new(plan, self.limits.joint_bounds.lower().len())?;
        AdmittedPlan::new(plan, &self.limits, poses.hold.clone())
    }

    // ROBOT-SAFETY: Build both corners from this admission's hold. Rebasing a
    // stale server snapshot could turn a gripper request into unintended travel.
    pub(crate) fn prepare_group_hold(&self, speed: JointSpeed) -> Result<MoveDecision, Rejection> {
        let poses = self
            .poses()
            .filter(|_| self.stationary_clearance_joints(Now::current()).is_some())
            .ok_or_else(|| {
                rejection(
                    RejectionReason::ControlGroupBusy,
                    "A synchronized hold needs a holding control group with joint feedback",
                )
            })?;
        let plan = CornerPlan {
            segments: vec![Segment {
                label: "hold".into(),
                corners: vec![poses.hold.clone(), poses.hold.clone()],
                initial_gripper_angle: None,
                final_gripper_angle: None,
                pass_through: None,
                minimum_duration_seconds: None,
                destination_position: None,
                destination_quaternion: None,
            }],
            peak_speed: speed.radians_per_second(),
            trajectory_limits: None,
        };
        self.prepare_move(plan, speed, MotionScope::Grouped)
    }

    pub(crate) fn prepare_move(
        &self,
        plan: CornerPlan,
        speed: JointSpeed,
        scope: MotionScope,
    ) -> Result<MoveDecision, Rejection> {
        let disposition = if let CommandState::Executing {
            command_id,
            settling: true,
        } = &self.command_state
            && matches!(scope, MotionScope::Individual)
            && !self.grouped_move_pending()
            && !self.shutdown_requested()
            && !self.mode().refuses_everything()
        {
            MoveDisposition::ReplaceSettling {
                command_id: command_id.clone(),
            }
        } else {
            if let Some(refused) = self.mode_rejection() {
                return Err(refused);
            }
            MoveDisposition::Queue
        };
        let poses = self
            .poses()
            .ok_or_else(|| rejection(RejectionReason::NotEnabled, "Not holding"))?;
        let start = match disposition {
            MoveDisposition::Queue => &poses.hold,
            MoveDisposition::ReplaceSettling { .. } => self
                .observation
                .as_ref()
                .map_or(&poses.hold, |observed| &observed.positions),
        };
        MoveDecision::prepare(plan, speed, scope, &self.limits, start, disposition)
    }

    pub(crate) fn submit_move(
        &mut self,
        label: &str,
        plan: CornerPlan,
        joint_speed: JointSpeed,
        short: ShortOfTarget,
        group: Option<SynchronizedMoveMembership>,
        now: Now,
    ) -> Result<CommandRecord, Rejection> {
        let decision = self.prepare_move(
            plan,
            joint_speed,
            if group.is_some() {
                MotionScope::Grouped
            } else {
                MotionScope::Individual
            },
        )?;
        Ok(self.apply_move(label, decision, short, group, now))
    }

    pub(crate) fn apply_move(
        &mut self,
        label: &str,
        decision: MoveDecision,
        short: ShortOfTarget,
        group: Option<SynchronizedMoveMembership>,
        now: Now,
    ) -> CommandRecord {
        let MoveDecision {
            plan,
            speed,
            disposition,
        } = decision;
        let replacing = matches!(disposition, MoveDisposition::ReplaceSettling { .. });
        let target = plan.final_segment();
        let record = self.new_record(
            label,
            RecordedCommand::Move {
                destination_joints: plan.final_corner().to_vec(),
                destination_position: target.destination_position,
                destination_quaternion: target.destination_quaternion,
                joint_speed: speed.radians_per_second(),
                effective_motion_limits: group.is_none().then(|| {
                    hebbian_contracts::EffectiveMotionLimits::new(
                        speed.radians_per_second(),
                        plan.trajectory_limits
                            .unwrap_or(self.limits.trajectory_limits),
                    )
                }),
                path_limited: short.path_limited,
                pose_limited: short.pose_limited,
                synchronized_move_id: group.as_ref().map(|group| group.id.as_str().to_owned()),
            },
            now,
        );
        let job = ControlGroupTask::Move {
            command_id: record.command_id.clone(),
            plan,
            group,
        };
        if let MoveDisposition::ReplaceSettling { command_id: old_id } = disposition {
            self.finish(
                &old_id,
                CommandOutcome::Superseded,
                Some(format!("Replaced by {} while settling", record.command_id)),
                now,
            );
        }
        self.enqueue(&record, job, replacing);
        record
    }

    pub(crate) fn check_reach(
        &self,
        position: [f64; 3],
        orientation: PoseOrientation,
    ) -> Result<ReachGoal, Rejection> {
        let Some(settings) = self.limits.pose_goals else {
            return Err(rejection(
                RejectionReason::InvalidTarget,
                "This controller has no policy loaded, so it cannot reach a pose",
            ));
        };
        if let Some(refused) = self.mode_rejection() {
            return Err(refused);
        }
        let axis = self.limits.jaw_closing_axis.ok_or_else(|| {
            rejection(
                RejectionReason::InvalidTarget,
                "Pose control requires a jaw closing axis",
            )
        })?;
        let quaternion = pose_orientation_quaternion(orientation, axis)
            .map_err(|why| rejection(RejectionReason::InvalidTarget, why.to_string()))?;
        Ok(ReachGoal {
            target: crate::kinematics::pose_from_xyzw(position, quaternion)
                .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))?,
            position_tolerance_meters: settings.position_tolerance_meters,
            orientation_tolerance_radians: settings.orientation_tolerance_radians,
        })
    }

    pub(super) fn submit_reach(
        &mut self,
        label: &str,
        position: [f64; 3],
        orientation: PoseOrientation,
        now: Now,
    ) -> Result<CommandRecord, Rejection> {
        let goal = self.check_reach(position, orientation)?;
        Ok(self.apply_reach(label, goal, now))
    }

    pub(crate) fn apply_reach(&mut self, label: &str, goal: ReachGoal, now: Now) -> CommandRecord {
        let record = self.new_record(
            label,
            RecordedCommand::PolicyReach {
                goal_pose: CommandPose {
                    position: goal.target.translation.vector.into(),
                    quaternion: goal.target.rotation.coords.into(),
                },
            },
            now,
        );
        let job = ControlGroupTask::Reach {
            command_id: record.command_id.clone(),
            goal,
        };
        self.enqueue(&record, job, false);
        record
    }

    fn live_target(
        &self,
        target: LiveTarget,
        joint_speed: Option<JointSpeed>,
    ) -> Result<(StreamGoal, Option<GripperTarget>), Rejection> {
        match target {
            LiveTarget::Joints {
                positions,
                gripper_angle,
            } => {
                let positions = crate::joint_limits::JointTarget::parse(
                    positions,
                    self.limits.joint_bounds.lower().len(),
                    self.limits.joint_bounds.lower(),
                    self.limits.joint_bounds.upper(),
                )
                .map_err(|error| rejection(RejectionReason::InvalidTarget, error.to_string()))?;
                let speed = JointSpeed::for_request(
                    joint_speed,
                    self.limits.default_joint_speed,
                    self.limits.max_joint_speed,
                )
                .map_err(|invalid| {
                    rejection(RejectionReason::InvalidTarget, invalid.to_string())
                })?;
                let gripper = gripper_angle
                    .map(|angle| self.check_gripper_target(angle, joint_speed))
                    .transpose()?;
                Ok((
                    StreamGoal::Joints {
                        positions,
                        joint_speed: speed,
                    },
                    gripper,
                ))
            }
            LiveTarget::LearnedPose {
                position,
                quaternion,
            } => {
                if self.limits.pose_goals.is_none() || joint_speed.is_some() {
                    return Err(rejection(
                        RejectionReason::InvalidTarget,
                        "A learned pose requires a loaded policy and no joint speed override",
                    ));
                }
                let target =
                    hebbian_robot_geometry::kinematics::stream_pose_from_xyzw(position, quaternion)
                        .map_err(|error| {
                            rejection(RejectionReason::InvalidTarget, error.to_string())
                        })?;
                Ok((StreamGoal::Pose(target), None))
            }
        }
    }

    fn update_live_motion(
        &mut self,
        command_id: &hebbian_contracts::CommandId,
        sequence: u64,
        target: LiveTarget,
        now: Now,
    ) -> Result<CommandRecord, Rejection> {
        let id = command_id.as_str();
        let Some(stream) = self.stream.as_ref().filter(|stream| {
            &stream.command_id == command_id
                && !stream.finish_requested
                && !self.stream_timed_out(id, now.instant)
        }) else {
            let outcome = self
                .records
                .get(id)
                .and_then(CommandRecord::outcome)
                .map_or_else(
                    || "inactive".to_owned(),
                    |outcome| format!("{outcome:?}").to_lowercase(),
                );
            return Err(rejection(
                RejectionReason::StreamEnded,
                format!("Live motion {id} ended ({outcome})"),
            ));
        };
        if sequence <= stream.sequence {
            return Err(rejection(
                RejectionReason::InvalidTarget,
                "Live target sequence must increase",
            ));
        }
        // INVARIANT: Check both targets before advancing the sequence or refreshing the deadline.
        let (goal, gripper) = self.live_target(target, stream.goal.joint_speed())?;
        if std::mem::discriminant(&stream.goal) != std::mem::discriminant(&goal) {
            return Err(rejection(
                RejectionReason::InvalidTarget,
                "A live motion cannot change target type",
            ));
        }
        let mut record = self.records[id].clone();
        record.command = goal.recorded();
        self.store(record.clone());
        self.install_live_target(&record, goal, gripper, sequence, now);
        Ok(record)
    }

    fn install_live_target(
        &mut self,
        record: &CommandRecord,
        goal: StreamGoal,
        gripper: Option<GripperTarget>,
        sequence: u64,
        now: Now,
    ) {
        self.stream = Some(HeldStreamGoal {
            command_id: record.command_id.clone(),
            goal,
            sequence,
            last_goal_at: now.instant,
            finish_requested: false,
        });
        if let Some(target) = gripper {
            self.apply_gripper(target, Some(record.command_id.clone()), now);
        }
    }

    pub(crate) fn check_gripper_target(
        &self,
        angle: JawAngle,
        requested_speed: Option<JointSpeed>,
    ) -> Result<GripperTarget, Rejection> {
        if self.shutdown_requested() {
            return Err(Self::shutting_down());
        }
        if self.mode().refuses_everything() {
            return Err(self.faulted_rejection());
        }
        // ROBOT-SAFETY: Replacing even a completed jaw target while the
        // synchronized arm is moving would escape its checked sweep.
        if self.grouped_move_pending() {
            return Err(rejection(
                RejectionReason::ControlGroupBusy,
                "Wait for synchronized motion to finish before changing the gripper",
            ));
        }
        gripper_target(&self.limits, angle, requested_speed, self.poses().is_some())
    }

    pub(super) fn submit_gripper(
        &mut self,
        angle: JawAngle,
        requested_speed: Option<JointSpeed>,
        now: Now,
    ) -> Result<CommandRecord, Rejection> {
        let target = self.check_gripper_target(angle, requested_speed)?;
        Ok(self.apply_gripper(target, None, now))
    }

    pub(crate) fn apply_waypoint_gripper(
        &mut self,
        target: GripperTarget,
        now: Now,
    ) -> hebbian_contracts::CommandId {
        let motion_id = self
            .active_command_id()
            .map(hebbian_contracts::CommandId::from);
        self.motion_advanced |= motion_id.is_some();
        if let Some(command) = self.gripper_command.as_mut()
            && motion_id.is_some()
            && command.stream_id == motion_id
            && let Some(mut record) = self.records.get(&command.command_id).cloned()
            && let RecordedCommand::Gripper {
                target_angle_radians,
                joint_speed,
                ..
            } = &mut record.command
        {
            // INVARIANT: The sequence waits on this receipt across all jaw goals owned by the move.
            command.pending_target = Some(target);
            *target_angle_radians = target.angle.radians();
            *joint_speed = target.speed.radians_per_second();
            let id = record.command_id.clone();
            self.store(record);
            return id;
        }
        self.apply_gripper(target, motion_id, now).command_id
    }

    pub(crate) fn apply_gripper(
        &mut self,
        target: GripperTarget,
        stream_command_id: Option<hebbian_contracts::CommandId>,
        now: Now,
    ) -> CommandRecord {
        if let Some(replaced) = self.gripper_command.take() {
            self.stop_gripper_command(&replaced, "Replaced by a newer gripper target", now);
        }
        let record = self.new_record(
            "set_gripper",
            RecordedCommand::Gripper {
                target_angle_radians: target.angle.radians(),
                joint_speed: target.speed.radians_per_second(),
                stream_command_id: stream_command_id.clone(),
            },
            now,
        );
        self.gripper_command = Some(GripperCommand {
            command_id: record.command_id.clone(),
            pending_target: Some(target),
            stream_id: stream_command_id,
        });
        self.store(record.clone());
        record
    }
}
