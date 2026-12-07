use anyhow::ensure;

use crate::config::ControllerConfig;

// CONSTRAINT: How far ahead of a measured joint a policy may set its target: the tracking
// guard's allowance at the joint's measured speed (capped at the top speed), so a policy trails
// its command exactly as far as the guard allows any controller.
// WHY: The servo's speed is proportional to the lead (about 9 rad/s per rad, measured on the
// follower and in simulation, i.e. 1 / following lag), so a fixed lead caps the joint's speed;
// at rest or blocked the policy may lead only by the static margin, like a held command.
// ROBOT-SAFETY: The servo reports load in proportion to the lead ([effort]
// reported_load_percent_per_radian_of_lead), so no joint leads further than its effort limit
// allows by that slope; a controller without the slope allows no policy lead law.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TargetLeadLaw {
    pub(crate) static_radians: f64,
    pub(crate) following_seconds: f64,
    pub(crate) max_joint_speed: f64,
    pub(crate) load_limited_radians: Vec<f64>,
}

impl TargetLeadLaw {
    pub(crate) fn of(config: &ControllerConfig) -> Self {
        let mut load_limited_radians = vec![f64::INFINITY; config.joint_count];
        if let Some(slopes) = &config.reported_load_percent_per_radian_of_lead {
            for ((limit, effort_limit), slope) in load_limited_radians
                .iter_mut()
                .zip(&config.joint_effort_limits)
                .zip(slopes)
            {
                *limit = effort_limit / slope;
            }
        }
        Self {
            static_radians: config.tracking_static_margin_radians,
            following_seconds: config.tracking_following_lag_seconds,
            max_joint_speed: config.max_joint_speed,
            load_limited_radians,
        }
    }

    pub(crate) fn allowance_speed(&self, measured_velocity: f64) -> f64 {
        measured_velocity.abs().min(self.max_joint_speed)
    }

    pub(crate) fn lead(&self, joint: usize, measured_velocity: f64) -> f64 {
        (self.static_radians + self.following_seconds * self.allowance_speed(measured_velocity))
            .min(self.load_limited_radians[joint])
    }

    // ROBOT-SAFETY: A model learned to move under its training law; under any other the
    // controller's clip and guard would not be the plant it was trained on.
    pub(crate) fn require_trained_under(&self, controller_law: &Self) -> anyhow::Result<()> {
        let matches = |left: f64, right: f64| (left - right).abs() <= 1e-9;
        ensure!(
            self.load_limited_radians.len() == controller_law.load_limited_radians.len()
                && self
                    .load_limited_radians
                    .iter()
                    .zip(&controller_law.load_limited_radians)
                    .all(|(trained, allowed)| matches(*trained, *allowed)),
            "The policy model was trained to lead its targets at most {:?} rad by the servos' reported load, but this controller allows {:?} rad: [effort] joint_effort_limits / reported_load_percent_per_radian_of_lead",
            self.load_limited_radians,
            controller_law.load_limited_radians
        );
        ensure!(
            matches(self.static_radians, controller_law.static_radians)
                && matches(self.following_seconds, controller_law.following_seconds)
                && matches(self.max_joint_speed, controller_law.max_joint_speed),
            "The policy model was trained to lead its targets by {} rad + {} s x speed (up to {} rad/s), but this controller allows {} rad + {} s x speed (up to {} rad/s): [tracking] static_margin_radians, following_lag_seconds and [policy] max_joint_speed",
            self.static_radians,
            self.following_seconds,
            self.max_joint_speed,
            controller_law.static_radians,
            controller_law.following_seconds,
            controller_law.max_joint_speed
        );
        Ok(())
    }
}
