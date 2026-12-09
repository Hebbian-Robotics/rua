use std::sync::Arc;

use anyhow::ensure;
use nalgebra::Isometry3;

use super::LearnedPolicy;
use crate::plant::Feedback;
use crate::robot::Robot;

pub(crate) struct PolicyRuntime {
    policy: Box<dyn LearnedPolicy>,
    robot: Arc<Robot>,
    tool_link: String,
    lower_limits: Vec<f64>,
    upper_limits: Vec<f64>,
}

impl PolicyRuntime {
    #[cfg(feature = "host")]
    pub(crate) fn new(
        policy: Box<dyn LearnedPolicy>,
        robot: Arc<Robot>,
        tool_link: String,
        lower_limits: &[f64],
        upper_limits: &[f64],
    ) -> anyhow::Result<Self> {
        ensure!(
            lower_limits.len() == upper_limits.len(),
            "The policy needs one lower and one upper joint limit per joint"
        );
        Ok(Self {
            policy,
            robot,
            tool_link,
            lower_limits: lower_limits.to_vec(),
            upper_limits: upper_limits.to_vec(),
        })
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
        feedback: &Feedback,
        target: &Isometry3<f64>,
    ) -> anyhow::Result<Vec<f64>> {
        let tool_pose = self.tool_pose(feedback)?;
        let mut joint_targets = self.policy.step(feedback, &tool_pose, target)?;
        limit_joint_targets(&self.lower_limits, &self.upper_limits, &mut joint_targets)?;
        Ok(joint_targets)
    }
}

fn limit_joint_targets(
    lower_limits: &[f64],
    upper_limits: &[f64],
    joint_targets: &mut [f64],
) -> anyhow::Result<()> {
    ensure!(
        joint_targets.len() == lower_limits.len(),
        "The policy produced targets for {} joints, but the arm has {}",
        joint_targets.len(),
        lower_limits.len()
    );
    ensure!(
        joint_targets.iter().all(|target| target.is_finite()),
        "The policy produced a non-finite joint target"
    );
    for ((target, lower), upper) in joint_targets.iter_mut().zip(lower_limits).zip(upper_limits) {
        *target = target.clamp(*lower, *upper);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_targets_are_validated_before_clamping() {
        let lower = [-2.0, -2.0];
        let upper = [2.0, 2.0];
        let mut targets = [lower[0] - 1.0, upper[1] + 1.0];
        limit_joint_targets(&lower, &upper, &mut targets).unwrap();
        assert_eq!(targets, [lower[0], upper[1]]);
        for mut invalid in [
            vec![0.0],
            vec![0.0; 3],
            vec![0.0, f64::NAN],
            vec![f64::INFINITY, 0.0],
        ] {
            assert!(limit_joint_targets(&lower, &upper, &mut invalid).is_err());
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn joint_goal_uses_the_bounds_the_runtime_was_built_with() {
        struct FixedTargets(Vec<f64>);

        impl LearnedPolicy for FixedTargets {
            fn reset(&mut self) {}

            fn take_inference_seconds(&mut self) -> f64 {
                0.0
            }

            fn step(
                &mut self,
                _feedback: &Feedback,
                _tool: &Isometry3<f64>,
                _target: &Isometry3<f64>,
            ) -> anyhow::Result<Vec<f64>> {
                Ok(self.0.clone())
            }
        }

        const URDF: &str = r#"<robot name="pivot">
          <link name="base"/>
          <link name="tool"/>
          <joint name="pivot" type="revolute"><parent link="base"/><child link="tool"/>
            <axis xyz="0 0 1"/><limit lower="-3" upper="3" effort="1" velocity="1"/></joint>
        </robot>"#;
        let path = std::env::temp_dir().join(format!("policy-runtime-{}.urdf", std::process::id()));
        std::fs::write(&path, URDF).unwrap();
        let robot = Arc::new(Robot::load(&path, &["pivot".to_owned()]).unwrap());
        let feedback = Feedback {
            positions: vec![0.0],
            ..Feedback::default()
        };
        let target = Isometry3::identity();
        let runtime_with = |targets: Vec<f64>| {
            PolicyRuntime::new(
                Box::new(FixedTargets(targets)),
                Arc::clone(&robot),
                "tool".to_owned(),
                &[-1.0],
                &[1.0],
            )
            .unwrap()
        };

        assert_eq!(
            runtime_with(vec![5.0])
                .joint_goal(&feedback, &target)
                .unwrap(),
            vec![1.0]
        );
        assert_eq!(
            runtime_with(vec![-5.0])
                .joint_goal(&feedback, &target)
                .unwrap(),
            vec![-1.0]
        );
        for invalid in [vec![0.0, 0.0], vec![f64::NAN], vec![f64::INFINITY]] {
            assert!(
                runtime_with(invalid)
                    .joint_goal(&feedback, &target)
                    .is_err()
            );
        }
        std::fs::remove_file(&path).ok();
    }
}
