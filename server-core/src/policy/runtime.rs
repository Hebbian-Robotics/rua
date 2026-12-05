use std::sync::Arc;

use anyhow::ensure;
use nalgebra::Isometry3;

use super::{LearnedPolicy, PolicyStep};
use crate::config::ControllerConfig;
use crate::plant::Feedback;
use crate::robot::Robot;

pub(crate) struct PolicyRuntime {
    policy: Box<dyn LearnedPolicy>,
    robot: Arc<Robot>,
    tool_link: String,
}

impl PolicyRuntime {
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
    ) -> anyhow::Result<PolicyStep> {
        let tool_pose = self.tool_pose(feedback)?;
        let mut step = self.policy.step(feedback, &tool_pose, target)?;
        ensure!(
            step.joint_target.len() == config.joint_count
                && step.allowance_speeds.len() == config.joint_count,
            "The policy produced targets for {} joints, but the arm has {}",
            step.joint_target.len(),
            config.joint_count
        );
        for ((target, lower), upper) in step
            .joint_target
            .iter_mut()
            .zip(&config.lower_limits)
            .zip(&config.upper_limits)
        {
            *target = target.clamp(*lower, *upper);
        }
        Ok(step)
    }
}
