use crate::control_group::ReachGoal;
use nalgebra::Isometry3;

pub(crate) struct ActiveReach {
    goal: ReachGoal,
    settled_seconds: f64,
    elapsed: f64,
    reach_deadline_seconds: f64,
    settle_dwell_seconds: f64,
    settled_velocity_radians_per_second: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReachStatus {
    Running,
    Settled,
    TimedOut,
}

impl ReachGoal {
    pub(crate) fn pose_errors(&self, tool: &Isometry3<f64>) -> (f64, f64) {
        (
            (tool.translation.vector - self.target.translation.vector).norm(),
            tool.rotation.angle_to(&self.target.rotation),
        )
    }
}

impl ActiveReach {
    pub(crate) fn new(goal: ReachGoal, settings: &crate::config::PolicyConfig) -> Self {
        Self {
            goal,
            settled_seconds: 0.0,
            elapsed: 0.0,
            reach_deadline_seconds: settings.reach_deadline_seconds,
            settle_dwell_seconds: settings.settle_dwell_seconds,
            settled_velocity_radians_per_second: settings.settled_velocity_radians_per_second,
        }
    }

    pub(crate) fn goal(&self) -> &ReachGoal {
        &self.goal
    }

    pub(crate) fn assess(
        &mut self,
        tool: &Isometry3<f64>,
        velocities: &[f64],
        interval: f64,
    ) -> ReachStatus {
        self.elapsed += interval;
        let (distance, angle) = self.goal.pose_errors(tool);
        let reached = distance <= self.goal.position_tolerance_meters
            && angle <= self.goal.orientation_tolerance_radians;
        let at_rest = velocities
            .iter()
            .all(|velocity| velocity.abs() <= self.settled_velocity_radians_per_second);
        self.settled_seconds = if reached && at_rest {
            self.settled_seconds + interval
        } else {
            0.0
        };
        if self.settled_seconds >= self.settle_dwell_seconds {
            ReachStatus::Settled
        } else if self.elapsed >= self.reach_deadline_seconds {
            ReachStatus::TimedOut
        } else {
            ReachStatus::Running
        }
    }
}
