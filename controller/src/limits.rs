use crate::config::ControllerConfig;
use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq)]
pub enum Trip {
    Tracking {
        failure: TrackingFailure,
        detail: String,
    },
    Effort(String),
    FeedbackFault(String),
    Deadline(String),
    InvalidSetpoint,
    SurfaceGuard(String),
    SelfCollision(String),
    InterGroup(String),
    ReferenceFilter(String),
    Trajectory(String),
    Policy(String),
    Gripper(String),
}

impl Trip {
    pub fn detail(&self) -> &str {
        match self {
            Self::Tracking { detail, .. }
            | Self::Effort(detail)
            | Self::FeedbackFault(detail)
            | Self::Deadline(detail)
            | Self::SurfaceGuard(detail)
            | Self::SelfCollision(detail)
            | Self::InterGroup(detail)
            | Self::ReferenceFilter(detail)
            | Self::Trajectory(detail)
            | Self::Policy(detail)
            | Self::Gripper(detail) => detail,
            Self::InvalidSetpoint => "Invalid servo setpoint",
        }
    }
}

impl std::fmt::Display for Trip {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.detail())
    }
}

#[must_use]
pub(crate) fn max_joint_deviation(left: &[f64], right: &[f64]) -> f64 {
    left.iter()
        .zip(right)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max)
}

#[derive(Debug, Clone, PartialEq)]
pub enum TrackingFailure {
    InvalidFeedback(&'static str),
    ExcessLag {
        joint: usize,
        error: f64,
        allowed: f64,
        commanded_velocity: f64,
    },
}

impl TrackingFailure {
    pub(crate) fn into_trip(
        self,
        config: &ControllerConfig,
        measured_velocities: &[f64],
        motion_speed: Option<(f64, f64)>,
    ) -> Trip {
        let detail = match self {
            Self::InvalidFeedback(detail) => detail.to_owned(),
            Self::ExcessLag {
                joint,
                error,
                allowed,
                commanded_velocity,
            } => {
                let name = config
                    .driven_joints
                    .get(joint)
                    .map_or("unknown", String::as_str);
                let mut detail = format!(
                    "Feedback tracking error on joint {joint} ({name}) was {error:.3} rad, past the {allowed:.3} rad allowance; commanded {commanded_velocity:.2} rad/s"
                );
                if let Some(measured) = measured_velocities
                    .get(joint)
                    .filter(|value| value.is_finite())
                {
                    let _ = write!(detail, ", measured {measured:.2} rad/s");
                }
                if let Some((planned_peak, fraction)) = motion_speed {
                    let _ = write!(
                        detail,
                        "; planned peak {planned_peak:.2} rad/s, adaptive speed request {:.0}%",
                        fraction * 100.0
                    );
                }
                detail
            }
        };
        Trip::Tracking {
            failure: self,
            detail,
        }
    }
}

pub(crate) fn validated_tracking_error(
    config: &ControllerConfig,
    measured: crate::motion_values::MeasuredPositions<'_>,
    commanded: &[f64],
    commanded_velocities: &[f64],
    policy_issued_speeds: Option<&[f64]>,
    interval_seconds: f64,
) -> Result<(), TrackingFailure> {
    let measured = measured.as_slice();
    if !(interval_seconds.is_finite()
        && (0.0..=config.loop_deadline_seconds).contains(&interval_seconds))
    {
        return Err(TrackingFailure::InvalidFeedback(
            "Invalid feedback interval",
        ));
    }
    for (joint, ((measured, commanded), velocity)) in measured
        .iter()
        .zip(commanded)
        .zip(commanded_velocities)
        .enumerate()
    {
        let error = (measured - commanded).abs();
        let allowed = match policy_issued_speeds {
            // INVARIANT: A blocked joint falls further behind every cycle and passes this:
            // the guard is also the stall check for a control group commanded to move.
            None => tracking_allowance_radians(
                config.tracking_following_lag_seconds,
                config.tracking_static_margin_radians,
                velocity.abs(),
            ),
            // WHY: A policy re-targets from the measured joint every cycle, at most the
            // allowance at the speed it measured ahead (TargetLeadLaw), and the servo answers
            // a few cycles late, so its error is its own lead and never accumulates: here the
            // guard catches a joint pushed away from its fresh target by more than the static
            // margin; the policy stall check catches a joint that does not follow.
            Some(issued_speeds) => {
                tracking_allowance_radians(
                    config.tracking_following_lag_seconds,
                    config.tracking_static_margin_radians,
                    issued_speeds[joint],
                ) + config.tracking_static_margin_radians
            }
        };
        if error > allowed {
            return Err(TrackingFailure::ExcessLag {
                joint,
                error,
                allowed,
                commanded_velocity: *velocity,
            });
        }
    }
    Ok(())
}

#[must_use]
pub(crate) fn tracking_allowance_radians(
    following_lag_seconds: f64,
    static_margin_radians: f64,
    speed: f64,
) -> f64 {
    speed * following_lag_seconds + static_margin_radians
}

pub(crate) fn check_effort(config: &ControllerConfig, efforts: &[f64]) -> Result<(), Trip> {
    if efforts
        .iter()
        .zip(&config.joint_effort_limits)
        .any(|(effort, limit)| effort.abs() > *limit)
    {
        return Err(Trip::Effort(format!("Effort limit: {efforts:?}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ControllerConfig {
        ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap()
    }

    #[test]
    fn the_tracking_allowance_grows_with_commanded_speed() {
        let config = config();
        let at_rest = [0.0, 0.0];
        let margin = config.tracking_static_margin_radians;
        let lag = config.tracking_following_lag_seconds;
        let past_margin = [margin + 0.01, 0.0];
        let trip = validated_tracking_error(
            &config,
            crate::motion_values::MeasuredPositions::new(&[0.0, 0.0], config.joint_count).unwrap(),
            &past_margin,
            &at_rest,
            None,
            0.01,
        );
        let trip = trip
            .unwrap_err()
            .into_trip(&config, &[0.03, 0.0], Some((1.2, 0.5)));
        assert!(matches!(
            trip,
            Trip::Tracking {
                failure: TrackingFailure::ExcessLag { joint: 0, .. },
                ..
            }
        ));
        let detail = trip.detail();
        assert!(detail.contains("joint 0 (a)"), "{detail}");
        assert!(
            detail.contains("commanded 0.00 rad/s, measured 0.03 rad/s"),
            "{detail}"
        );
        assert!(
            detail.contains("planned peak 1.20 rad/s, adaptive speed request 50%"),
            "{detail}"
        );
        let fast_enough = [0.01 / lag + 0.1, 0.0];
        assert!(
            validated_tracking_error(
                &config,
                crate::motion_values::MeasuredPositions::new(&[0.0, 0.0], config.joint_count)
                    .unwrap(),
                &past_margin,
                &fast_enough,
                None,
                0.01
            )
            .is_ok()
        );
    }

    #[test]
    fn a_policy_command_trips_only_when_the_joint_is_pushed_away_from_its_fresh_target() {
        let config = config();
        let margin = config.tracking_static_margin_radians;
        let lag = config.tracking_following_lag_seconds;
        let static_command = [0.0, 0.0];
        let trips = |error: f64, issued_speed: f64| {
            validated_tracking_error(
                &config,
                crate::motion_values::MeasuredPositions::new(&[0.0, 0.0], config.joint_count)
                    .unwrap(),
                &[error, 0.0],
                &static_command,
                Some(&[issued_speed, 0.0]),
                0.01,
            )
            .is_err()
        };
        // INVARIANT: Issued at rest, a full lead passes while a push past an extra margin trips.
        assert!(!trips(margin + 0.001, 0.0));
        assert!(!trips(2.0 * margin - 0.01, 0.0));
        assert!(trips(2.0 * margin + 0.01, 0.0));
        // INVARIANT: Issued at 2 rad/s, the same applies on top of the speed-based lead.
        assert!(!trips(2.0 * margin + 2.0 * lag - 0.01, 2.0));
        assert!(trips(2.0 * margin + 2.0 * lag + 0.01, 2.0));
    }

    #[test]
    fn malformed_feedback_and_intervals_are_rejected() {
        let config = config();
        assert!(
            crate::motion_values::MeasuredPositions::new(&[f64::NAN, 0.0], config.joint_count)
                .is_err()
        );
        assert!(crate::motion_values::MeasuredPositions::new(&[0.0], config.joint_count).is_err());
        let positions =
            crate::motion_values::MeasuredPositions::new(&[0.0, 0.0], config.joint_count).unwrap();
        assert!(
            validated_tracking_error(&config, positions, &[0.0, 0.0], &[0.0, 0.0], None, 0.5)
                .is_err()
        );
    }

    #[test]
    fn missing_or_nonfinite_motion_feedback_cannot_enter_the_cycle() {
        let config = config();
        let mut feedback = crate::plant::Feedback {
            positions: vec![0.0; 2],
            velocities: vec![0.0; 2],
            efforts: vec![0.0; 2],
            gripper_angle: Some(0.0),
            ..Default::default()
        };
        assert!(feedback.validate_for_cycle(&config).is_ok());
        feedback.velocities.pop();
        assert!(feedback.validate_for_cycle(&config).is_err());
        feedback.velocities.push(0.0);
        feedback.efforts[0] = f64::NAN;
        assert!(feedback.validate_for_cycle(&config).is_err());
    }

    #[test]
    fn an_effort_past_a_joints_limit_trips() {
        let config = config();
        assert!(check_effort(&config, &[9.0, -9.0]).is_ok());
        assert!(matches!(
            check_effort(&config, &[0.0, -11.0]),
            Err(Trip::Effort(_))
        ));
    }
}
