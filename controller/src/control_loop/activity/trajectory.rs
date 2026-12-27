use super::super::TrajectoryTracking;
use super::{Activity, Loop, MotionCompletion, MotionEffects, MotionOutput};
use crate::control_group::{AdmittedPlan, SynchronizedMoveMembership};
use crate::corner_path::{MIN_TRACKING_SPEED_FRACTION, MotionEnd, MotionSupervisor};
use crate::limits::{Trip, max_joint_deviation};
use crate::plant::Feedback;
use crate::reference_filter::Reference;
use hebbian_contracts::{Checkpoint, CommandOutcome, CommandPhase, GripperResult};

// WHY: Start easing off before the tracking guard trips. Ruckig applies the new
// cap from the current reference state, keeping its acceleration and jerk limits.
fn tracking_speed_fraction(
    feedback: &Feedback,
    commanded: &[f64],
    commanded_velocities: &[f64],
    following_lag: f64,
    static_margin: f64,
    requested_speed: f64,
) -> f64 {
    let mut fraction: f64 = 1.0;
    for (((measured, measured_velocity), commanded), commanded_velocity) in feedback
        .positions
        .iter()
        .zip(&feedback.velocities)
        .zip(commanded)
        .zip(commanded_velocities)
    {
        let lead = commanded - measured;
        if lead * commanded_velocity <= 0.0
            || lead * measured_velocity <= 0.0
            || lead.abs() < 0.02
            || measured_velocity.abs() < 0.1
        {
            continue;
        }
        let excess_lag = lead.abs() / measured_velocity.abs() - following_lag;
        if excess_lag > 0.0 {
            // WHY: Leave room for the guard allowance to shrink while braking.
            let speed_with_margin = 0.55 * static_margin / excess_lag;
            fraction = fraction
                .min((speed_with_margin / requested_speed).clamp(MIN_TRACKING_SPEED_FRACTION, 1.0));
        }
    }
    // WHY: Avoid replanning on tiny fluctuations in the velocity estimate.
    (fraction * 20.0).round() / 20.0
}

pub(in crate::control_loop) struct ActiveMotion {
    pub(super) speed_fraction: f64,
    pub(super) supervisor: MotionSupervisor,
    pub(super) checkpoints_sent: usize,
    initial_gripper_angle: Option<hebbian_contracts::JawAngle>,
    rehome_gripper_notes: Vec<String>,
    pub(super) waypoint_gripper_command: Option<hebbian_contracts::CommandId>,
}

enum WaypointGripperStatus {
    Waiting,
    Complete,
    HomeFailed(String),
}

fn gripper_reached(
    record: &hebbian_contracts::CommandRecord,
    target: hebbian_contracts::JawAngle,
    limits: Option<&crate::config::GripperLimits>,
) -> bool {
    record.outcome() == Some(CommandOutcome::Completed)
        && matches!(
            &record.phase,
            CommandPhase::Finished { completion, .. }
                if matches!(completion.gripper, Some(
                    GripperResult::Reached { measured_angle_radians }
                    | GripperResult::StoppedShort { measured_angle_radians, .. }
                ) if limits.is_some_and(|limits|
                        (measured_angle_radians - target.radians()).abs()
                            <= limits.position_tolerance_radians))
        )
}

impl ActiveMotion {
    fn gripper_target(
        &self,
        core: &crate::control_group::ControlGroupCore,
        angle: hebbian_contracts::JawAngle,
        max_joint_speed: f64,
    ) -> Result<crate::control_group::GripperTarget, Trip> {
        // WHY: Rehome's bookend jaw moves occur while the arm holds still. They
        // can use the configured limit independently of the slower joint travel.
        let speed = if self.initial_gripper_angle.is_some()
            || self.supervisor.final_gripper_angle().is_some()
        {
            max_joint_speed
        } else {
            self.supervisor.requested_joint_speed()
        };
        let speed = hebbian_contracts::JointSpeed::new(speed)
            .map_err(|error| Trip::Trajectory(error.to_string()))?;
        core.check_gripper_target(angle, Some(speed))
            .map_err(|failure| Trip::Gripper(failure.detail))
    }

    fn waypoint_gripper_status(
        &mut self,
        core: &crate::control_group::ControlGroupCore,
        gripper_limits: Option<&crate::config::GripperLimits>,
    ) -> Result<WaypointGripperStatus, Trip> {
        let Some(command_id) = &self.waypoint_gripper_command else {
            return Ok(WaypointGripperStatus::Complete);
        };
        let record = core
            .record(command_id)
            .ok_or_else(|| Trip::Gripper("Lost the waypoint jaw command record".into()))?;
        let Some(outcome) = record.outcome() else {
            return Ok(WaypointGripperStatus::Waiting);
        };
        if let Some(saved_angle) = self.supervisor.final_gripper_angle() {
            if outcome != CommandOutcome::Completed {
                return Ok(WaypointGripperStatus::HomeFailed(
                    record
                        .detail()
                        .unwrap_or("The jaw command failed at home")
                        .to_owned(),
                ));
            }
            // WHY: The joints are home. A completed jaw move can stop at contact or a calibrated limit.
            if !gripper_reached(record, saved_angle, gripper_limits) {
                let detail = record
                    .detail()
                    .unwrap_or("The jaw did not complete its move");
                self.rehome_gripper_notes.push(format!(
                    "Saved gripper opening was not reached (target {:.3} rad): {detail}",
                    saved_angle.radians()
                ));
            }
        } else if outcome != CommandOutcome::Completed {
            return Err(Trip::Trajectory(format!(
                "Waypoint gripper command ended with {outcome:?}"
            )));
        }
        self.waypoint_gripper_command = None;
        Ok(WaypointGripperStatus::Complete)
    }
}

// INVARIANT: This control group's part of a grouped motion. The group's one trajectory is stepped
// by the loop that runs every control group, not by the control group.
pub(in crate::control_loop) struct ActiveGroupMember {
    pub(in crate::control_loop) group: SynchronizedMoveMembership,
    pub(in crate::control_loop) plan: crate::control_group::AdmittedPlan,
    pub(in crate::control_loop) stop_reason: Option<String>,
    pub(super) motion_speed: Option<(f64, f64)>,
}

#[derive(Clone, Default)]
pub(in crate::control_loop) struct MotionProgress {
    pub(in crate::control_loop) checkpoints: Vec<Checkpoint>,
    pub(in crate::control_loop) end: Option<MotionEnd>,
    pub(in crate::control_loop) final_pose: Vec<f64>,
}

pub(in crate::control_loop) struct GroupReference {
    pub(in crate::control_loop) reference: Reference,
    pub(in crate::control_loop) segment: Option<&'static str>,
    pub(in crate::control_loop) progress: MotionProgress,
    pub(in crate::control_loop) motion_speed: (f64, f64),
}

impl Loop<'_> {
    pub(in crate::control_loop) fn tracking_fraction(
        &self,
        feedback: &Feedback,
        planned_peak: f64,
    ) -> f64 {
        if self.trajectory_tracking == TrajectoryTracking::SlowOnLag {
            tracking_speed_fraction(
                feedback,
                &self.previous_command,
                &self.commanded_velocities,
                self.config.tracking_following_lag_seconds,
                self.config.tracking_static_margin_radians,
                planned_peak,
            )
        } else {
            1.0
        }
    }

    pub(in crate::control_loop) fn start_motion(
        &mut self,
        plan: AdmittedPlan,
    ) -> anyhow::Result<()> {
        let initial_gripper_angle = plan.segments[0].initial_gripper_angle;
        let supervisor = MotionSupervisor::from_validated(
            plan.into_validated(),
            &self.config.motion,
            self.config.tracking_following_lag_seconds,
            self.config.control_timing.maximum_step_seconds,
        )?;
        if initial_gripper_angle.is_some() {
            supervisor.copy_reference_to(&mut self.reference);
        }
        self.hold_at = None;
        self.activity = Activity::Motion(Box::new(ActiveMotion {
            supervisor,
            speed_fraction: 1.0,
            checkpoints_sent: 0,
            initial_gripper_angle,
            rehome_gripper_notes: Vec::new(),
            waypoint_gripper_command: None,
        }));
        Ok(())
    }

    pub(in crate::control_loop) fn start_group_member(
        &mut self,
        plan: crate::control_group::AdmittedPlan,
        group: SynchronizedMoveMembership,
    ) {
        self.hold_at = None;
        self.activity = Activity::Group(Box::new(ActiveGroupMember {
            group,
            plan,
            stop_reason: None,
            motion_speed: None,
        }));
    }

    pub(super) fn motion_reference(
        &mut self,
        interval: f64,
        feedback: &Feedback,
        stop: bool,
    ) -> Result<MotionEffects, Trip> {
        let Activity::Motion(active) = &self.activity else {
            return Err(Trip::Trajectory("No motion is running".into()));
        };
        if stop {
            let checkpoints = active
                .supervisor
                .new_checkpoints(active.checkpoints_sent)
                .to_vec();
            let detail = if active.initial_gripper_angle.is_some() {
                "Stopped before the gripper confirmed opening; the object may still be held"
            } else {
                "Stopped"
            };
            return Ok(self.prepare_stop_write(checkpoints, detail.into()));
        }
        if self.core.take_supersede() {
            // INVARIANT: A new command replaced this one while it only settled; the control group holds
            // where it measures, and the new motion plans from there.
            self.filter.reset(&feedback.positions);
            self.hold_at = Some(feedback.positions.clone());
            self.core.superseded_motion_ended(&feedback.positions);
            self.activity = Activity::Idle;
            self.reference.set_at_rest(&feedback.positions, None);
            return Ok(MotionEffects::default());
        }
        let speed_fraction =
            self.tracking_fraction(feedback, active.supervisor.planned_peak_joint_speed());
        if let Some(effects) = self.initial_gripper_reference(feedback)? {
            return Ok(effects);
        }
        let Activity::Motion(active) = &mut self.activity else {
            return Err(Trip::Trajectory("No motion is running".into()));
        };
        active.supervisor.advance_with_speed_fraction(
            &feedback.positions,
            interval,
            speed_fraction,
        )?;
        active.speed_fraction = speed_fraction;
        active.supervisor.copy_reference_to(&mut self.reference);
        let settling_at_end = active.supervisor.settling_at_end();
        let new = active
            .supervisor
            .new_checkpoints(active.checkpoints_sent)
            .to_vec();
        let mut end = active.supervisor.end();
        match active.waypoint_gripper_status(&self.core, self.config.gripper.as_ref())? {
            WaypointGripperStatus::Waiting if end == Some(MotionEnd::Reached) => {
                end = None;
            }
            WaypointGripperStatus::HomeFailed(detail) => {
                return Ok(self.prepare_measured_hold(
                    CommandOutcome::Failed,
                    Some(detail),
                    feedback,
                ));
            }
            WaypointGripperStatus::Waiting | WaypointGripperStatus::Complete => {}
        }
        self.core.set_segment(active.supervisor.segment_label());
        let gripper_angle = match end {
            _ if new.is_empty() => None,
            Some(MotionEnd::Reached) => active.supervisor.final_gripper_angle(),
            None => active.supervisor.waypoint_gripper(active.checkpoints_sent),
            Some(MotionEnd::StoppedShort | MotionEnd::TrajectoryTimedOut) => None,
        };
        let waypoint_gripper = gripper_angle
            .map(|angle| active.gripper_target(&self.core, angle, self.config.max_joint_speed))
            .transpose()?;
        if end == Some(MotionEnd::Reached) && waypoint_gripper.is_some() {
            end = None;
        }
        let progress = MotionProgress {
            checkpoints: new,
            end,
            final_pose: if end.is_none() {
                Vec::new()
            } else {
                active.supervisor.final_pose().to_vec()
            },
        };
        self.core.set_settling(
            settling_at_end
                && active.waypoint_gripper_command.is_none()
                && waypoint_gripper.is_none(),
        );
        let mut effects = self.prepare_motion_effects(feedback, progress);
        effects.waypoint_gripper = waypoint_gripper;
        Ok(effects)
    }

    fn initial_gripper_reference(
        &mut self,
        feedback: &Feedback,
    ) -> Result<Option<MotionEffects>, Trip> {
        let Activity::Motion(active) = &mut self.activity else {
            return Err(Trip::Trajectory("No motion is running".into()));
        };
        // ROBOT-SAFETY: Hold the initial joint pose until the bounded release attempt finishes.
        // A completed attempt may stop short. Refused or failed commands still block travel.
        if let Some(angle) = active.initial_gripper_angle {
            let Some(command_id) = &active.waypoint_gripper_command else {
                let target =
                    active.gripper_target(&self.core, angle, self.config.max_joint_speed)?;
                self.core.set_segment(Some("release_gripper"));
                return Ok(Some(MotionEffects {
                    waypoint_gripper: Some(target),
                    ..MotionEffects::default()
                }));
            };
            let record = self.core.record(command_id).ok_or_else(|| {
                Trip::Gripper(
                    "Lost the release jaw command record; the object may still be held".into(),
                )
            })?;
            let Some(outcome) = record.outcome() else {
                return Ok(Some(MotionEffects::default()));
            };
            if outcome != CommandOutcome::Completed {
                let detail = record
                    .detail()
                    .unwrap_or("The jaw did not reach the open position");
                return Ok(Some(self.prepare_measured_hold(
                    CommandOutcome::Failed,
                    Some(format!(
                        "Gripper release failed before rehome. The object may still be held. {detail}"
                    )),
                    feedback,
                )));
            }
            if !gripper_reached(record, angle, self.config.gripper.as_ref()) {
                active.rehome_gripper_notes.push(format!(
                    "Gripper release stopped short of full opening: {}",
                    record
                        .detail()
                        .unwrap_or("The jaw did not reach the open position")
                ));
            }
            active.initial_gripper_angle = None;
            active.waypoint_gripper_command = None;
        }
        Ok(None)
    }

    fn prepare_motion_effects(
        &mut self,
        feedback: &Feedback,
        progress: MotionProgress,
    ) -> MotionEffects {
        let MotionProgress {
            checkpoints,
            end,
            final_pose,
        } = progress;
        let (outcome, detail, hold) = match end {
            None => {
                return MotionEffects {
                    waypoint_gripper: None,
                    checkpoints,
                    completion: None,
                };
            }
            Some(MotionEnd::TrajectoryTimedOut) => {
                let error = max_joint_deviation(&feedback.positions, &final_pose);
                return self.prepare_braking_hold(
                    checkpoints,
                    CommandOutcome::TimedOut,
                    format!("Trajectory did not finish before its deadline; remaining joint error {error:.4} rad"),
                );
            }
            Some(MotionEnd::StoppedShort) => {
                let errors: Vec<String> = feedback
                    .positions
                    .iter()
                    .zip(&final_pose)
                    .map(|(measured, target)| format!("{:.3}", (measured - target).abs()))
                    .collect();
                (
                    CommandOutcome::StoppedShort,
                    format!(
                        "Settling deadline expired; remaining joint errors (rad): [{}]",
                        errors.join(", ")
                    ),
                    feedback.positions.clone(),
                )
            }
            Some(MotionEnd::Reached) => {
                let final_error =
                    max_joint_deviation(&feedback.positions, &self.reference.positions);
                let mut detail = format!("Final joint error {final_error:.4} rad");
                if let Activity::Motion(active) = &self.activity {
                    for note in &active.rehome_gripper_notes {
                        detail.push_str(". ");
                        detail.push_str(note);
                    }
                }
                (CommandOutcome::Completed, detail, final_pose)
            }
        };
        self.reference.set_at_rest(&hold, None);
        MotionEffects {
            waypoint_gripper: None,
            checkpoints,
            completion: Some(MotionCompletion {
                outcome,
                detail: Some(detail),
                hold,
            }),
        }
    }

    pub(super) fn group_reference(
        &mut self,
        feedback: &Feedback,
        stop: bool,
        group: Option<Result<&GroupReference, &Trip>>,
    ) -> Result<MotionOutput, Trip> {
        let Activity::Group(member) = &mut self.activity else {
            return Err(Trip::Trajectory("No group motion is running".into()));
        };
        if let Some(reason) = member
            .stop_reason
            .clone()
            .or_else(|| stop.then(|| "Stopped".to_owned()))
        {
            return Ok(MotionOutput::Independent(
                self.prepare_stop_write(Vec::new(), reason),
            ));
        }
        let Some(share) = group else {
            self.reference.set_at_rest(self.filter.positions(), None);
            return Ok(MotionOutput::None);
        };
        let share = share.map_err(Clone::clone)?;
        self.reference.copy_from(&share.reference);
        self.core.set_segment(share.segment);
        member.motion_speed = Some(share.motion_speed);
        let effects = self.prepare_motion_effects(feedback, share.progress.clone());
        Ok(MotionOutput::Synchronized(effects))
    }
}
