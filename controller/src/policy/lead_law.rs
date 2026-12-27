#[cfg(feature = "host")]
use anyhow::ensure;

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
    pub(crate) fn allowance_speed(&self, measured_velocity: f64) -> f64 {
        measured_velocity.abs().min(self.max_joint_speed)
    }

    pub(crate) fn lead(&self, joint: usize, measured_velocity: f64) -> f64 {
        (self.static_radians + self.following_seconds * self.allowance_speed(measured_velocity))
            .min(self.load_limited_radians[joint])
    }

    #[cfg(feature = "host")]
    pub(super) fn limit_target(
        &self,
        joint: usize,
        measured_position: f64,
        measured_velocity: f64,
        desired_position: f64,
    ) -> f64 {
        let lead = self.lead(joint, measured_velocity);
        desired_position.clamp(measured_position - lead, measured_position + lead)
    }

    // ROBOT-SAFETY: A model learned to move under its training law; under any other the
    // controller's clip and guard would not be the plant it was trained on.
    #[cfg(feature = "host")]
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

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::TargetLeadLaw;

    fn configured_controller_law() -> TargetLeadLaw {
        TargetLeadLaw {
            static_radians: 0.1,
            following_seconds: 0.11,
            max_joint_speed: 2.5,
            load_limited_radians: vec![0.4, 0.4, 0.25, 0.4, 0.4],
        }
    }

    #[test]
    fn a_target_leads_the_joint_by_the_tracking_allowance_at_its_measured_speed() {
        let law = configured_controller_law();
        // WHY: A constant action names one target, so it holds the arm still as it settles.
        for measured in [0.45, 0.5, 0.55] {
            assert!((law.limit_target(0, measured, 0.0, 0.5) - 0.5).abs() < 1e-12);
        }
        // INVARIANT: At rest or blocked, the static margin; moving, the lag times speed on top
        // of it, whichever way the joint turns; never more than at top speed.
        for (velocity, lead) in [(0.0, 0.1), (1.0, 0.21), (-1.0, 0.21), (9.0, 0.375)] {
            assert!((law.limit_target(1, 0.0, velocity, 5.0) - lead).abs() < 1e-12);
            assert!((law.limit_target(1, 0.0, velocity, -5.0) + lead).abs() < 1e-12);
        }
        // ROBOT-SAFETY: A joint whose servo would report its effort limit at a shorter lead leads no further.
        for (velocity, lead) in [(1.0, 0.21), (9.0, 0.25)] {
            assert!((law.limit_target(2, 0.0, velocity, 5.0) - lead).abs() < 1e-12);
        }
    }

    #[test]
    fn a_model_trained_under_another_lead_law_is_refused() {
        let trained = configured_controller_law();
        trained
            .require_trained_under(&configured_controller_law())
            .unwrap();
        for controller_law in [
            TargetLeadLaw {
                static_radians: 0.12,
                ..configured_controller_law()
            },
            TargetLeadLaw {
                following_seconds: 0.05,
                ..configured_controller_law()
            },
            TargetLeadLaw {
                max_joint_speed: 1.0,
                ..configured_controller_law()
            },
            TargetLeadLaw {
                load_limited_radians: vec![0.4, 0.4, 0.3, 0.4, 0.4],
                ..configured_controller_law()
            },
            TargetLeadLaw {
                load_limited_radians: vec![f64::INFINITY; 5],
                ..configured_controller_law()
            },
        ] {
            assert!(
                trained.require_trained_under(&controller_law).is_err(),
                "accepted {controller_law:?}"
            );
        }
    }
}
