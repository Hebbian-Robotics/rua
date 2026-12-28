mod learned;
mod trajectory;

use super::TrajectoryTracking;
use super::tool_pose::ToolPose;
use crate::config::ControllerConfig;
use crate::control_group::{ControlGroupCore, Now, StreamGoal};
use crate::gripper::GripperController;
use crate::limits::{Trip, check_effort, validated_tracking_error};
use crate::motion_guards::{
    build_guard, build_self_collision, clamp_setpoint, guard_command, load_shared_robot,
};
use crate::plant::Feedback;
use crate::policy::{ActiveReach, PolicyRuntime, TargetLeadLaw};
use crate::reference_filter::{Reference, ReferenceFilter};
use crate::self_collision::SelfCollisionGuard;
use crate::surface_guard::SurfaceGuard;
use hebbian_contracts::{Checkpoint, CommandOutcome};
pub(super) use learned::policy_failure;
use nalgebra::Isometry3;
use trajectory::ActiveMotion;
pub(super) use trajectory::{ActiveGroupMember, GroupReference, MotionProgress};

#[derive(Clone, Copy)]
pub(super) enum PolicySession {
    Continue,
    Reset,
}

pub(super) struct PolicyRequest {
    pub(super) session: PolicySession,
    pub(super) target: Isometry3<f64>,
}

pub(super) enum MotionPlan {
    ReferenceReady(MotionOutput),
    Infer(PolicyRequest),
}

#[derive(Default)]
pub(super) struct MotionEffects {
    waypoint_gripper: Option<crate::control_group::GripperTarget>,
    checkpoints: Vec<Checkpoint>,
    completion: Option<MotionCompletion>,
}

pub(super) enum MotionOutput {
    None,
    Independent(MotionEffects),
    Synchronized(MotionEffects),
}

impl MotionOutput {
    pub(super) fn ends_motion(&self) -> bool {
        match self {
            Self::None => false,
            Self::Independent(effects) | Self::Synchronized(effects) => {
                effects.completion.is_some()
            }
        }
    }
}

struct MotionCompletion {
    outcome: CommandOutcome,
    detail: Option<String>,
    hold: Vec<f64>,
}

pub(super) struct ActiveStream {
    pub(super) command_id: hebbian_contracts::CommandId,
    pub(super) policy_session: PolicySession,
}

pub(super) enum Activity {
    Idle,
    Motion(Box<ActiveMotion>),
    Group(Box<ActiveGroupMember>),
    Stream(ActiveStream),
    Reach(Box<ActiveReach>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShutdownReturn {
    Pending,
    Attempted,
    SkippedAfterTrip,
}

#[derive(Clone, Copy)]
pub(super) struct PolicyStallLimit {
    pub(super) stall_seconds: f64,
    pub(super) settled_speed: f64,
}

pub(super) struct Loop<'a> {
    trajectory_tracking: TrajectoryTracking,
    pub(super) config: &'a ControllerConfig,
    pub(super) core: ControlGroupCore,
    pub(super) filter: ReferenceFilter,
    pub(super) guard: Option<SurfaceGuard>,
    pub(super) self_collision: Option<std::sync::Arc<SelfCollisionGuard>>,
    pub(super) policy: Option<PolicyRuntime>,
    pub(super) policy_stall_limit: Option<PolicyStallLimit>,
    pub(super) policy_lead_law: TargetLeadLaw,
    pub(super) tool: Option<ToolPose>,
    pub(super) activity: Activity,
    pub(super) previous_command: Vec<f64>,
    pub(super) commanded_velocities: Vec<f64>,
    // INVARIANT: Whether the command last written to the plant came from the policy, the joint
    // speeds its target leads were allowed for (TargetLeadLaw), and whether each joint sat at the
    // full lead; committed only after a write succeeds so guards always match `previous_command`.
    pub(super) policy_command_issued: bool,
    pub(super) policy_issued_speeds: Vec<f64>,
    pub(super) policy_at_full_lead: Vec<bool>,
    pub(super) pending_policy_command_issued: bool,
    pub(super) pending_policy_issued_speeds: Vec<f64>,
    pub(super) pending_policy_at_full_lead: Vec<bool>,
    // INVARIANT: How long each joint has had its committed policy target at the full lead while
    // barely moving; accumulated on feedback against the active command and reset when a
    // non-policy command succeeds.
    pub(super) policy_stalled_seconds: Vec<f64>,
    pub(super) next_command: Vec<f64>,
    pub(super) reference: Reference,
    pub(super) hold_at: Option<Vec<f64>>,
    // INVARIANT: Why the control group last tripped, while the check that tripped it still fails.
    // A tripped control group already holds; tripping again would move that hold point
    // and repeat the event. It also refuses new motion until the check passes.
    pub(super) tripped: Option<Trip>,
    pub(super) shutdown_return: ShutdownReturn,
    pub(super) gripper: Option<GripperController>,
    pub(super) gripper_command: Option<hebbian_contracts::CommandId>,
}

impl Loop<'_> {
    pub(super) fn control_group(&mut self) -> &mut ControlGroupCore {
        &mut self.core
    }

    pub(super) fn powered(&self) -> bool {
        matches!(
            self.core.mode(),
            hebbian_contracts::ControlGroupMode::Holding
                | hebbian_contracts::ControlGroupMode::Moving
        )
    }

    pub(super) fn power_up(&mut self, positions: &[f64], gripper_angle: Option<f64>) {
        self.gripper = self
            .config
            .gripper
            .as_ref()
            .zip(gripper_angle)
            .map(|(limits, angle)| GripperController::new(limits, &self.config.motion, angle));
        self.gripper_command = None;
        self.filter.reset(positions);
        self.previous_command.clear();
        self.previous_command.extend_from_slice(positions);
        self.commanded_velocities.fill(0.0);
        self.policy_command_issued = false;
        self.policy_at_full_lead.fill(false);
        self.pending_policy_command_issued = false;
        self.pending_policy_at_full_lead.fill(false);
        self.policy_stalled_seconds.fill(0.0);
        self.hold_at = None;
        self.tripped = None;
        self.activity = Activity::Idle;
    }

    // INVARIANT: Torque is off: no goal, hold or trip survives it. The state machine ends
    // the command that was running.
    pub(super) fn power_down(&mut self) {
        self.activity = Activity::Idle;
        self.policy_command_issued = false;
        self.policy_at_full_lead.fill(false);
        self.pending_policy_command_issued = false;
        self.pending_policy_at_full_lead.fill(false);
        self.policy_stalled_seconds.fill(0.0);
        self.gripper = None;
        self.gripper_command = None;
        self.hold_at = None;
        self.tripped = None;
    }

    pub(super) fn cycle_failure(
        &self,
        validated: &crate::plant::TrustedFeedback<'_>,
        interval: f64,
        deadline_missed: Option<String>,
    ) -> Option<Trip> {
        let feedback = validated.feedback;
        deadline_missed.map(Trip::Deadline).or_else(|| {
            validated_tracking_error(
                self.config,
                validated.positions,
                &self.previous_command,
                &self.commanded_velocities,
                self.policy_command_issued
                    .then_some(self.policy_issued_speeds.as_slice()),
                interval,
            )
            .err()
            .map(|failure| {
                let motion_speed = match &self.activity {
                    Activity::Motion(active)
                        if self.trajectory_tracking == TrajectoryTracking::SlowOnLag =>
                    {
                        Some((
                            active.supervisor.planned_peak_joint_speed(),
                            active.speed_fraction,
                        ))
                    }
                    Activity::Group(member) => member.motion_speed,
                    Activity::Idle
                    | Activity::Motion(_)
                    | Activity::Stream(_)
                    | Activity::Reach(_) => None,
                };
                failure.into_trip(self.config, &feedback.velocities, motion_speed)
            })
            .or_else(|| check_effort(self.config, &feedback.efforts).err())
            .or_else(|| feedback.fault.clone().map(Trip::FeedbackFault))
        })
    }

    pub(super) fn prepare_trip(&mut self, trip: Trip, feedback: &Feedback) -> String {
        self.filter.reset(&feedback.positions);
        self.pending_policy_command_issued = false;
        self.pending_policy_at_full_lead.fill(false);
        self.hold_at = Some(feedback.positions.clone());
        self.activity = Activity::Idle;
        // ROBOT-SAFETY: A trip during shutdown disables return-to-rest so the control group releases in
        // place even if transient trip inputs (like policy stall) clear after holding.
        if self.core.shutdown_requested() {
            self.shutdown_return = ShutdownReturn::SkippedAfterTrip;
        }
        let reason = trip.detail().to_owned();
        self.tripped = Some(trip);
        reason
    }

    fn jaw_angle_refusal(
        &self,
        previous_angle: f64,
        angle: f64,
        feedback: &Feedback,
    ) -> anyhow::Result<Option<String>> {
        let positions = &feedback.positions;
        if let Some(guard) = &self.self_collision
            && let Some(reason) = guard.collision(positions, Some(angle))?
        {
            return Ok(Some(reason));
        }
        if let Some(guard) = &self.guard
            && let Some(reason) = guard.jaw_descent_reason(positions, previous_angle, angle)?
        {
            return Ok(Some(reason));
        }
        Ok(None)
    }

    // ROBOT-SAFETY: Refuse jaw motion if the arm is tripped or geometry checks cannot run; never substitute an unchecked target.
    pub(super) fn safe_jaw_target(
        &self,
        requested: f64,
        measured: f64,
        feedback: &Feedback,
    ) -> Result<f64, String> {
        if let Some(reason) = &self.tripped {
            return Err(format!("The control group is tripped: {reason}"));
        }
        let mut last_safe = measured;
        for fraction in crate::robot::path_sample_fractions(&[measured], &[requested]) {
            let candidate = measured + (requested - measured) * fraction;
            match self.jaw_angle_refusal(last_safe, candidate, feedback) {
                Err(error) => return Err(format!("{error:#}")),
                Ok(Some(_)) => break,
                Ok(None) => last_safe = candidate,
            }
        }
        Ok(last_safe)
    }

    pub(super) fn request_group_stop(&mut self, detail: &str) {
        if let Activity::Group(member) = &mut self.activity {
            member.stop_reason.get_or_insert_with(|| detail.to_owned());
            self.core.stop_pending_gripper(detail, Now::current());
        }
    }

    pub(super) fn start_stream(&mut self, command_id: hebbian_contracts::CommandId) {
        self.hold_at = None;
        self.activity = Activity::Stream(ActiveStream {
            command_id,
            policy_session: PolicySession::Reset,
        });
    }

    pub(super) fn end_activity(
        &mut self,
        outcome: CommandOutcome,
        detail: Option<String>,
        hold: Option<Vec<f64>>,
        now: Now,
    ) {
        self.activity = Activity::Idle;
        self.hold_at = hold;
        let hold = self
            .hold_at
            .get_or_insert_with(|| self.filter.stopping_position());
        self.core.motion_ended(outcome, detail, hold, now);
        self.reference.set_at_rest(hold, None);
    }

    pub(super) fn prepare_stop_write(
        &mut self,
        checkpoints: Vec<Checkpoint>,
        detail: String,
    ) -> MotionEffects {
        self.prepare_braking_hold(checkpoints, CommandOutcome::Stopped, detail)
    }

    fn prepare_braking_hold(
        &mut self,
        checkpoints: Vec<Checkpoint>,
        outcome: CommandOutcome,
        detail: String,
    ) -> MotionEffects {
        let hold = self
            .hold_at
            .get_or_insert_with(|| self.filter.stopping_position());
        self.reference.set_at_rest(hold, None);
        MotionEffects {
            waypoint_gripper: None,
            checkpoints,
            completion: Some(MotionCompletion {
                outcome,
                detail: Some(detail),
                hold: hold.clone(),
            }),
        }
    }

    pub(super) fn prepare_measured_hold(
        &mut self,
        outcome: CommandOutcome,
        detail: Option<String>,
        feedback: &Feedback,
    ) -> MotionEffects {
        let hold = feedback.positions.clone();
        self.filter.reset(&hold);
        self.reference.set_at_rest(&hold, None);
        MotionEffects {
            waypoint_gripper: None,
            checkpoints: Vec::new(),
            completion: Some(MotionCompletion {
                outcome,
                detail,
                hold,
            }),
        }
    }

    // ROBOT-SAFETY: When stopping or timing out a moving policy command, seed the braking filter
    // from measured position and velocity rather than the policy's target-lead setpoint (which
    // would sit past the static tracking margin) or a zero-velocity snap (which would trip
    // ExcessLag as the control group coasts through servo delay).
    pub(super) fn prepare_policy_braking_hold(
        &mut self,
        outcome: CommandOutcome,
        detail: Option<String>,
        feedback: &Feedback,
    ) -> MotionEffects {
        self.filter
            .seed_measured(&feedback.positions, &feedback.velocities);
        let hold = self.filter.stopping_position();
        self.hold_at = Some(hold.clone());
        self.reference.set_at_rest(&hold, None);
        MotionEffects {
            waypoint_gripper: None,
            checkpoints: Vec::new(),
            completion: Some(MotionCompletion {
                outcome,
                detail,
                hold,
            }),
        }
    }

    pub(super) fn commit_motion_effects(&mut self, effects: MotionEffects, now: Now) {
        if let Activity::Motion(active) = &mut self.activity {
            if let Some(target) = effects.waypoint_gripper {
                active.waypoint_gripper_command =
                    Some(self.core.apply_waypoint_gripper(target, now));
            }
            active.checkpoints_sent += effects.checkpoints.len();
        }
        for checkpoint in effects.checkpoints {
            self.core.add_checkpoint(checkpoint);
        }
        if let Some(completion) = effects.completion {
            self.end_activity(
                completion.outcome,
                completion.detail,
                Some(completion.hold),
                now,
            );
        }
    }

    fn stream_reference(
        &mut self,
        feedback: &Feedback,
        stop: bool,
        now: Now,
    ) -> Result<MotionPlan, Trip> {
        let Activity::Stream(stream) = &mut self.activity else {
            return Err(Trip::Trajectory("No stream is running".into()));
        };
        let policy_active = matches!(stream.policy_session, PolicySession::Continue);
        if stop {
            let effects = if policy_active {
                self.prepare_policy_braking_hold(
                    CommandOutcome::Stopped,
                    Some("Stopped".into()),
                    feedback,
                )
            } else {
                self.prepare_stop_write(Vec::new(), "Stopped".into())
            };
            return Ok(MotionPlan::ReferenceReady(MotionOutput::Independent(
                effects,
            )));
        }
        let command_id = stream.command_id.as_str();
        let timed_out = self.core.stream_timed_out(command_id, now.instant);
        match self.core.stream_goal(command_id) {
            None => Err(Trip::Trajectory("The stream has no goal".into())),
            Some(_) if timed_out => {
                let detail = format!("No goal for {} s", self.config.stream_goal_timeout_seconds);
                let effects = if policy_active {
                    self.prepare_policy_braking_hold(
                        CommandOutcome::Stopped,
                        Some(detail),
                        feedback,
                    )
                } else {
                    self.prepare_stop_write(Vec::new(), detail)
                };
                Ok(MotionPlan::ReferenceReady(MotionOutput::Independent(
                    effects,
                )))
            }
            Some(_) if self.core.stream_finish_requested(command_id) => {
                let detail = "Stream released".to_owned();
                let effects = if policy_active {
                    self.prepare_policy_braking_hold(
                        CommandOutcome::Completed,
                        Some(detail),
                        feedback,
                    )
                } else {
                    self.prepare_braking_hold(Vec::new(), CommandOutcome::Completed, detail)
                };
                Ok(MotionPlan::ReferenceReady(MotionOutput::Independent(
                    effects,
                )))
            }
            Some((
                StreamGoal::Joints {
                    positions,
                    joint_speed,
                },
                _,
            )) => {
                stream.policy_session = PolicySession::Reset;
                self.hold_at = None;
                self.reference
                    .set_at_rest(positions.as_slice(), Some(joint_speed.radians_per_second()));
                Ok(MotionPlan::ReferenceReady(MotionOutput::None))
            }
            Some((StreamGoal::Pose(target), _)) => {
                self.hold_at = None;
                Ok(MotionPlan::Infer(PolicyRequest {
                    session: stream.policy_session,
                    target: *target,
                }))
            }
        }
    }

    pub(super) fn plan_motion(
        &mut self,
        interval: f64,
        feedback: &Feedback,
        group: Option<Result<&GroupReference, &Trip>>,
        now: Now,
    ) -> Result<MotionPlan, Trip> {
        self.pending_policy_command_issued = false;
        self.pending_policy_at_full_lead.fill(false);
        let stop = self.core.stop_requested();
        let effects = match self.activity {
            Activity::Motion(_) => {
                MotionOutput::Independent(self.motion_reference(interval, feedback, stop)?)
            }
            Activity::Group(_) => self.group_reference(feedback, stop, group)?,
            Activity::Stream(_) => return self.stream_reference(feedback, stop, now),
            Activity::Reach(_) => return self.reach_reference(interval, feedback, stop),
            Activity::Idle => {
                let hold = self
                    .hold_at
                    .get_or_insert_with(|| self.filter.positions().to_vec());
                self.reference.set_at_rest(hold, None);
                MotionOutput::None
            }
        };
        Ok(MotionPlan::ReferenceReady(effects))
    }

    pub(super) fn guard_setpoint(
        &mut self,
        effects: &MotionOutput,
        interval: f64,
        feedback: &Feedback,
    ) -> Result<(), Trip> {
        let policy_command = !effects.ends_motion()
            && (matches!(self.activity, Activity::Reach(_))
                || matches!(
                    &self.activity,
                    Activity::Stream(stream) if matches!(stream.policy_session, PolicySession::Continue)
                ));
        // WHY: Smooth the terminal hold from the commanded velocity so a stop brakes
        // instead of freezing, including when completion still awaits the write.
        let smooth_destination =
            effects.ends_motion() || matches!(self.activity, Activity::Stream(_) | Activity::Idle);
        if smooth_destination && !policy_command {
            self.filter
                .apply(&self.reference, interval, &mut self.next_command)?;
        } else {
            self.filter.follow(&self.reference);
            self.next_command.clone_from(&self.reference.positions);
        }
        clamp_setpoint(self.config, &mut self.next_command, &self.previous_command);
        guard_command(
            self.config,
            self.guard.as_ref(),
            self.self_collision.as_deref(),
            &self.next_command,
            &self.previous_command,
            &feedback.positions,
            feedback.gripper_angle,
        )
    }
}

pub(super) fn initialize_loop<'a>(
    config: &'a ControllerConfig,
    mut core: ControlGroupCore,
    first: &Feedback,
    trajectory_tracking: TrajectoryTracking,
) -> anyhow::Result<Loop<'a>> {
    let robot = load_shared_robot(config)?;
    let reference = Reference::at_rest(&first.positions, None);
    let guard = build_guard(config, robot.as_ref())?;
    let self_collision = build_self_collision(config, robot.as_ref())?.map(|mut collision| {
        collision.surface_floor = guard.as_ref().map(|guard| guard.floor);
        std::sync::Arc::new(collision)
    });
    if let (Some(guard), Some(base)) = (&self_collision, &config.base_pose) {
        core.continuous_settings = Some((
            config.motion.clone(),
            config.control_timing.maximum_step_seconds,
        ));
        core.group_collision = Some(crate::self_collision::CollisionParticipant {
            guard: guard.clone(),
            base: crate::kinematics::base_pose_isometry(base),
            gripper_angle: first.gripper_angle,
        });
    }
    let policy_lead_law = config.policy_lead_law();
    Ok(Loop {
        trajectory_tracking,
        config,
        core,
        filter: ReferenceFilter::new(config, &first.positions)?,
        guard,
        self_collision,
        policy: config
            .policy
            .as_ref()
            .map(|settings| {
                crate::policy::configured_runtime(
                    config,
                    settings,
                    &policy_lead_law,
                    robot.as_ref(),
                )
            })
            .transpose()?,
        policy_lead_law,
        policy_stall_limit: config.policy.as_ref().map(|settings| PolicyStallLimit {
            stall_seconds: settings.stall_seconds,
            settled_speed: settings.settled_velocity_radians_per_second,
        }),
        tool: ToolPose::new(config, robot.as_ref())?,
        activity: Activity::Idle,
        next_command: first.positions.clone(),
        commanded_velocities: vec![0.0; first.positions.len()],
        policy_command_issued: false,
        policy_issued_speeds: vec![0.0; first.positions.len()],
        policy_at_full_lead: vec![false; first.positions.len()],
        pending_policy_command_issued: false,
        pending_policy_issued_speeds: vec![0.0; first.positions.len()],
        pending_policy_at_full_lead: vec![false; first.positions.len()],
        policy_stalled_seconds: vec![0.0; first.positions.len()],
        previous_command: first.positions.clone(),
        reference,
        hold_at: None,
        tripped: None,
        shutdown_return: ShutdownReturn::Pending,
        gripper: None,
        gripper_command: None,
    })
}
