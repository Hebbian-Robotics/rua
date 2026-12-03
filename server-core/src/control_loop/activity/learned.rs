// INVARIANT: Learned-policy adaptation produces references and advances command state; hardware writes and setpoint guards remain in the common loop.

use super::{Activity, Loop, MotionOutput, MotionPlan, PolicyRequest, PolicySession};
use crate::arm::ReachGoal;
use crate::limits::Trip;
use crate::plant::Feedback;
use crate::policy::{ActiveReach, ReachStatus};
use crate::so101::policy::{PolicyStep, TargetLeadLaw};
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
            return Ok(MotionPlan::ReferenceReady(MotionOutput::Arm(
                self.prepare_stop_write(Vec::new(), "Stopped".into()),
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
                let effects = self.prepare_measured_hold(
                    CommandOutcome::TimedOut,
                    Some("The pose was not reached before the deadline".into()),
                    feedback,
                );
                return Ok(MotionPlan::ReferenceReady(MotionOutput::Arm(effects)));
            }
            ReachStatus::Settled => {
                let effects = self.prepare_measured_hold(CommandOutcome::Completed, None, feedback);
                return Ok(MotionPlan::ReferenceReady(MotionOutput::Arm(effects)));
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
    // barely moves. A free joint passes the settle speed within 0.1 s of a full lead (servo
    // delay included), so one held longer than [policy] stall_seconds is stalled.
    pub(in crate::control_loop) fn adopt_policy_step(
        &mut self,
        feedback: &Feedback,
        step: &PolicyStep,
    ) -> Result<MotionOutput, Trip> {
        let settings = self
            .config
            .policy
            .as_ref()
            .ok_or_else(|| Trip::Policy("No policy execution settings".into()))?;
        let lead_law = TargetLeadLaw::of(self.config);
        let cycle_seconds = 1.0 / self.config.frequency_hertz;
        for (joint, stalled_seconds) in self.policy_stalled_seconds.iter_mut().enumerate() {
            let lead = (step.joint_target[joint] - feedback.positions[joint]).abs();
            let speed = feedback.velocities[joint].abs();
            *stalled_seconds = stalled_seconds_after_cycle(
                *stalled_seconds,
                joint,
                lead,
                speed,
                &lead_law,
                settings.settled_velocity_radians_per_second,
                cycle_seconds,
            );
            if *stalled_seconds > settings.stall_seconds {
                let name = self
                    .config
                    .driven_joints
                    .get(joint)
                    .map_or("unknown", String::as_str);
                return Err(Trip::Policy(format!(
                    "Joint {joint} ({name}) stalled: the policy held its target {lead:.3} rad ahead for {stalled_seconds:.2} s while it moved at {speed:.2} rad/s"
                )));
            }
        }
        if let Activity::Stream(stream) = &mut self.activity {
            stream.policy_session = PolicySession::Continue;
        }
        self.reference
            .set_at_rest(&step.joint_target, Some(self.config.max_joint_speed));
        self.policy_issued_speeds
            .copy_from_slice(&step.allowance_speeds);
        self.policy_command_issued = true;
        Ok(MotionOutput::None)
    }
}

fn stalled_seconds_after_cycle(
    stalled_seconds: f64,
    joint: usize,
    lead: f64,
    speed: f64,
    lead_law: &TargetLeadLaw,
    settled_speed: f64,
    cycle_seconds: f64,
) -> f64 {
    let at_full_lead = lead >= lead_law.lead(joint, speed) - 1e-9;
    if at_full_lead && speed <= settled_speed {
        stalled_seconds + cycle_seconds
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::stalled_seconds_after_cycle;
    use crate::so101::policy::TargetLeadLaw;

    const LAW: TargetLeadLaw = TargetLeadLaw {
        static_radians: 0.1,
        following_seconds: 0.11,
        max_joint_speed: 2.5,
        load_limited_radians: [f64::INFINITY; 5],
    };

    fn seconds_held(leads_and_speeds: &[(f64, f64)]) -> f64 {
        leads_and_speeds.iter().fold(0.0, |held, &(lead, speed)| {
            stalled_seconds_after_cycle(held, 0, lead, speed, &LAW, 0.15, 0.02)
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
    }
}
