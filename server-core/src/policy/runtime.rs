use std::sync::Arc;

use anyhow::ensure;
use nalgebra::Isometry3;

use super::LearnedPolicy;
use crate::config::ControllerConfig;
use crate::plant::Feedback;
use crate::robot::Robot;

pub(crate) struct PolicyRuntime {
    policy: Box<dyn LearnedPolicy>,
    robot: Arc<Robot>,
    tool_link: String,
}

impl PolicyRuntime {
    #[cfg(feature = "host")]
    pub(crate) fn new(
        policy: Box<dyn LearnedPolicy>,
        robot: Arc<Robot>,
        tool_link: String,
    ) -> Self {
        Self {
            policy,
            robot,
            tool_link,
        }
    }

    pub(crate) fn take_inference_seconds(&mut self) -> f64 {
        self.policy.take_inference_seconds()
    }

    pub(crate) fn reset(&mut self) {
        self.policy.reset();
    }

    pub(crate) fn tool_pose(&self, feedback: &Feedback) -> anyhow::Result<Isometry3<f64>> {
        self.robot
            .pose_at(&self.tool_link, &feedback.positions, feedback.gripper_angle)
    }

    pub(crate) fn joint_goal(
        &mut self,
        config: &ControllerConfig,
        feedback: &Feedback,
        target: &Isometry3<f64>,
    ) -> anyhow::Result<Vec<f64>> {
        let tool_pose = self.tool_pose(feedback)?;
        let mut joint_targets = self.policy.step(feedback, &tool_pose, target)?;
        limit_joint_targets(config, &mut joint_targets)?;
        Ok(joint_targets)
    }
}

fn limit_joint_targets(config: &ControllerConfig, joint_targets: &mut [f64]) -> anyhow::Result<()> {
    ensure!(
        joint_targets.len() == config.joint_count,
        "The policy produced targets for {} joints, but the arm has {}",
        joint_targets.len(),
        config.joint_count
    );
    ensure!(
        joint_targets.iter().all(|target| target.is_finite()),
        "The policy produced a non-finite joint target"
    );
    for ((target, lower), upper) in joint_targets
        .iter_mut()
        .zip(&config.lower_limits)
        .zip(&config.upper_limits)
    {
        *target = target.clamp(*lower, *upper);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_targets_are_validated_before_clamping() {
        let config = ControllerConfig::parse(crate::config::TEST_CONFIG).unwrap();
        let mut targets = [config.lower_limits[0] - 1.0, config.upper_limits[1] + 1.0];
        limit_joint_targets(&config, &mut targets).unwrap();
        assert_eq!(targets, [config.lower_limits[0], config.upper_limits[1]]);
        for mut invalid in [
            vec![0.0],
            vec![0.0; 3],
            vec![0.0, f64::NAN],
            vec![f64::INFINITY, 0.0],
        ] {
            assert!(limit_joint_targets(&config, &mut invalid).is_err());
        }
    }
}
