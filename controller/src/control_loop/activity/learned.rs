// INVARIANT: Learned-policy adaptation produces references and advances command state; hardware writes and setpoint guards remain in the common loop.

use super::{Activity, Loop, MotionOutput, MotionPlan, PolicyRequest, PolicySession};
use crate::control_group::ReachGoal;
use crate::limits::Trip;
use crate::plant::Feedback;
use crate::policy::{ActiveReach, ReachStatus, TargetLeadLaw};
use anyhow::Context;
use hebbian_contracts::CommandOutcome;

pub(in crate::control_loop) fn policy_failure(error: &anyhow::Error) -> Trip {
    Trip::Policy(format!("Policy failed: {error:#}"))
}

impl Loop<'_> {
    pub(in crate::control_loop) fn start_reach(&mut self, goal: ReachGoal) -> anyhow::Result<()> {
        let runtime = self
            .policy
            .as_mut()
            .context("A pose goal arrived but no policy is loaded")?;
        runtime.reset();
        self.hold_at = None;
        self.activity = Activity::Reach(Box::new(ActiveReach::new(
            goal,
            self.config
                .policy
                .as_ref()
                .context("No policy execution settings")?,
        )));
        Ok(())
    }

    pub(super) fn reach_reference(
        &mut self,
        interval: f64,
        feedback: &Feedback,
        stop: bool,
    ) -> Result<MotionPlan, Trip> {
        if stop {
            return Ok(MotionPlan::ReferenceReady(MotionOutput::Independent(
                self.prepare_policy_braking_hold(
                    CommandOutcome::Stopped,
                    Some("Stopped".into()),
                    feedback,
                ),
            )));
        }
        let Activity::Reach(active) = &mut self.activity else {
            return Err(Trip::Policy("No pose command is running".into()));
        };
        let runtime = self
            .policy
            .as_ref()
            .ok_or_else(|| Trip::Policy("No policy is loaded".into()))?;
        let tool = runtime
            .tool_pose(feedback)
            .map_err(|error| policy_failure(&error))?;
        match active.assess(&tool, &feedback.velocities, interval) {
            ReachStatus::Running => {}
            ReachStatus::TimedOut => {
                let effects = self.prepare_policy_braking_hold(
                    CommandOutcome::TimedOut,
                    Some("The pose was not reached before the deadline".into()),
                    feedback,
                );
                return Ok(MotionPlan::ReferenceReady(MotionOutput::Independent(
                    effects,
                )));
            }
            ReachStatus::Settled => {
                let effects = self.prepare_measured_hold(CommandOutcome::Completed, None, feedback);
                return Ok(MotionPlan::ReferenceReady(MotionOutput::Independent(
                    effects,
                )));
            }
        }
        let goal = active.goal();
        Ok(MotionPlan::Infer(PolicyRequest {
            session: PolicySession::Continue,
            target: goal.target,
        }))
    }

    // ROBOT-SAFETY: A policy re-targets from the measured joint every cycle, so a blocked joint
    // never falls behind its command; it shows as a target held at the full lead while the joint
    // barely moves. Accumulate elapsed wall time against the LAST COMMITTED policy target (not a
    // proposed one) so pre-policy cycles are never charged and failed writes never drop stall time.
    pub(in crate::control_loop) fn advance_policy_stall(
        &mut self,
        feedback: &Feedback,
        elapsed_seconds: f64,
    ) -> Option<Trip> {
        if !self.policy_command_issued {
            return None;
        }
        let limits = self.policy_stall_limit?;
        let cycle_seconds = elapsed_seconds.max(0.0);
        for (joint, (&was_at_full_lead, stalled)) in self
            .policy_at_full_lead
            .iter()
            .zip(self.policy_stalled_seconds.iter_mut())
            .enumerate()
        {
            let lead = (self.previous_command[joint] - feedback.positions[joint]).abs();
            let speed = feedback.velocities[joint].abs();
            // ROBOT-SAFETY: Require both that the committed command was issued at full lead AND
            // that the joint still sits at full lead now, so a joint that reaches its target during
            // a failed-write glitch clears stall time instead of tripping at zero remaining lead.
            let still_at_full_lead =
                was_at_full_lead && is_at_full_lead(joint, lead, speed, &self.policy_lead_law);
            *stalled = stalled_seconds_after_cycle(
                *stalled,
                still_at_full_lead,
                speed,
                limits.settled_speed,
                cycle_seconds,
            );
            if *stalled > limits.stall_seconds {
                let name = self
                    .config
                    .driven_joints
                    .get(joint)
                    .map_or("unknown", String::as_str);
                return Some(Trip::Policy(format!(
                    "Joint {joint} ({name}) stalled: the policy held its target {lead:.3} rad ahead for {stalled:.2} s while it moved at {speed:.2} rad/s"
                )));
            }
        }
        None
    }

    pub(in crate::control_loop) fn adopt_policy_step(
        &mut self,
        feedback: &Feedback,
        joint_targets: &[f64],
    ) -> Result<MotionOutput, Trip> {
        let _ = self
            .config
            .policy
            .as_ref()
            .ok_or_else(|| Trip::Policy("No policy execution settings".into()))?;
        for (joint, pending_full_lead) in self.pending_policy_at_full_lead.iter_mut().enumerate() {
            let lead = (joint_targets[joint] - feedback.positions[joint]).abs();
            let speed = feedback.velocities[joint].abs();
            *pending_full_lead = is_at_full_lead(joint, lead, speed, &self.policy_lead_law);
        }
        if let Activity::Stream(stream) = &mut self.activity {
            stream.policy_session = PolicySession::Continue;
        }
        self.reference
            .set_at_rest(joint_targets, Some(self.config.max_joint_speed));
        for (allowance_speed, measured_velocity) in self
            .pending_policy_issued_speeds
            .iter_mut()
            .zip(&feedback.velocities)
        {
            *allowance_speed = self.policy_lead_law.allowance_speed(*measured_velocity);
        }
        self.pending_policy_command_issued = true;
        Ok(MotionOutput::None)
    }
}

fn is_at_full_lead(joint: usize, lead: f64, speed: f64, lead_law: &TargetLeadLaw) -> bool {
    lead >= lead_law.lead(joint, speed) - 1e-9
}

fn stalled_seconds_after_cycle(
    stalled_seconds: f64,
    at_full_lead: bool,
    speed: f64,
    settled_speed: f64,
    cycle_seconds: f64,
) -> f64 {
    if at_full_lead && speed <= settled_speed {
        stalled_seconds + cycle_seconds
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::{is_at_full_lead, stalled_seconds_after_cycle};
    use crate::policy::TargetLeadLaw;

    fn law() -> TargetLeadLaw {
        TargetLeadLaw {
            static_radians: 0.1,
            following_seconds: 0.11,
            max_joint_speed: 2.5,
            load_limited_radians: vec![f64::INFINITY; 5],
        }
    }

    fn seconds_held(leads_and_speeds: &[(f64, f64)]) -> f64 {
        leads_and_speeds.iter().fold(0.0, |held, &(lead, speed)| {
            let at_full = is_at_full_lead(0, lead, speed, &law());
            stalled_seconds_after_cycle(held, at_full, speed, 0.15, 0.02)
        })
    }

    #[test]
    fn only_a_joint_held_at_the_full_lead_without_moving_counts_toward_a_stall() {
        // INVARIANT: Blocked at full static lead with zero speed accumulates stall time.
        assert!((seconds_held(&[(0.1, 0.0); 15]) - 0.3).abs() < 1e-9);
        // INVARIANT: A free joint starts moving within servo delay and clears the count.
        let mut starting = vec![(0.1, 0.0); 5];
        starting.push((0.1 + 0.11 * 0.9, 0.9));
        assert_eq!(seconds_held(&starting), 0.0);
        // INVARIANT: Holding against gravity inside the lead, or settled, never counts.
        assert_eq!(seconds_held(&[(0.095, 0.0); 50]), 0.0);
        assert_eq!(seconds_held(&[(0.01, 0.02); 50]), 0.0);
        // ROBOT-SAFETY: Slow hardware cycles accumulate elapsed wall time, not nominal 20 ms ticks.
        let mut slow_held = 0.0;
        for _ in 0..3 {
            slow_held = stalled_seconds_after_cycle(slow_held, true, 0.0, 0.15, 0.1);
        }
        assert!(
            slow_held > 0.25,
            "expected >0.25 s after three 0.1 s cycles, got {slow_held}"
        );
    }
}
