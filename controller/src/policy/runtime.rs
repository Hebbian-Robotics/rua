use std::sync::Arc;

use anyhow::ensure;
use nalgebra::Isometry3;

use super::{LearnedPolicy, TargetLeadLaw};
use crate::plant::Feedback;
use crate::robot::Robot;

pub(crate) struct PolicyRuntime {
    policy: Box<dyn LearnedPolicy>,
    robot: Arc<Robot>,
    tool_link: String,
    lead_law: TargetLeadLaw,
    lower_limits: Vec<f64>,
    upper_limits: Vec<f64>,
}

impl PolicyRuntime {
    #[cfg(feature = "host")]
    pub(crate) fn new(
        policy: Box<dyn LearnedPolicy>,
        robot: Arc<Robot>,
        tool_link: String,
        lead_law: TargetLeadLaw,
        lower_limits: &[f64],
        upper_limits: &[f64],
    ) -> anyhow::Result<Self> {
        ensure!(
            lower_limits.len() == upper_limits.len()
                && lower_limits.len() == lead_law.load_limited_radians.len(),
            "The policy needs lower, upper and lead limits for every joint"
        );
        Ok(Self {
            policy,
            robot,
            tool_link,
            lead_law,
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
        let joint_count = self.lower_limits.len();
        ensure!(
            feedback.positions.len() == joint_count
                && feedback.velocities.len() == joint_count
                && feedback
                    .positions
                    .iter()
                    .chain(&feedback.velocities)
                    .all(|value| value.is_finite()),
            "The policy needs a finite position and velocity for every joint"
        );
        let tool_pose = self.tool_pose(feedback)?;
        let mut targets = self.policy.step(feedback, &tool_pose, target)?;
        ensure!(
            targets.len() == joint_count,
            "The policy produced targets for {} joints, but the control group has {joint_count}",
            targets.len()
        );
        // ROBOT-SAFETY: The same bounds apply before either preview or live control
        // sees a proposal. If the joint and lead ranges are disjoint, refuse it.
        for (joint, proposed) in targets.iter_mut().enumerate() {
            ensure!(
                proposed.is_finite(),
                "The policy produced a non-finite joint target"
            );
            let lower = self.lower_limits[joint];
            let upper = self.upper_limits[joint];
            *proposed = self.lead_law.limit_target(
                joint,
                feedback.positions[joint],
                feedback.velocities[joint],
                proposed.clamp(lower, upper),
            );
            ensure!(
                (lower..=upper).contains(proposed),
                "Joint {joint} cannot meet both policy lead and joint limits"
            );
        }
        Ok(targets)
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::policy::{self, ControlGroupLayout, PolicyDefinition, ProfileLayout};
    use std::path::Path;

    struct Pivot;
    struct FixedTargets(Vec<f64>);

    impl PolicyDefinition for Pivot {
        fn name(&self) -> &'static str {
            "pivot"
        }

        fn control_frequency_hertz(&self) -> f64 {
            25.0
        }

        fn validate_profile(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()> {
            ensure!(layout.joint_names == ["pivot"], "Expected a pivot");
            Ok(())
        }

        fn validate_control_group(&self, layout: &ControlGroupLayout<'_>) -> anyhow::Result<()> {
            ensure!(layout.joint_count == 1, "Expected a single joint");
            Ok(())
        }

        fn load(
            &self,
            model: &Path,
            _urdf: &Path,
            _lead_law: &TargetLeadLaw,
        ) -> anyhow::Result<Box<dyn LearnedPolicy>> {
            let targets = std::fs::read_to_string(model)?
                .split_whitespace()
                .map(str::parse)
                .collect::<Result<Vec<f64>, _>>()?;
            Ok(Box::new(FixedTargets(targets)))
        }
    }

    impl LearnedPolicy for FixedTargets {
        fn reset(&mut self) {}

        fn step(
            &mut self,
            _feedback: &Feedback,
            _tool: &Isometry3<f64>,
            _target: &Isometry3<f64>,
        ) -> anyhow::Result<Vec<f64>> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn registered_policies_cannot_exceed_joint_or_measured_lead_limits() {
        const URDF: &str = r#"<robot name="pivot">
          <link name="base"/>
          <link name="tool"/>
          <joint name="pivot" type="revolute"><parent link="base"/><child link="tool"/>
            <axis xyz="0 0 1"/><limit lower="-3" upper="3" effort="1" velocity="1"/></joint>
        </robot>"#;
        assert!(policy::install(&[&Pivot, &Pivot]).is_err());
        policy::install(&[&Pivot]).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pivot.urdf");
        let model = directory.path().join("targets");
        std::fs::write(&path, URDF).unwrap();
        let joints = ["pivot".to_owned()];
        let robot = Arc::new(Robot::load(&path, &joints).unwrap());
        let mut settings = policy::test_policy_config("pivot");
        settings.onnx = model.display().to_string();
        let layout = ProfileLayout {
            control_group_count: 1,
            joint_names: &joints,
            has_base_poses: false,
        };
        let rate = policy::profile_frequency_hertz(&settings.kind, &layout).unwrap();
        assert!((rate - 25.0).abs() < 1e-12);
        let law = TargetLeadLaw {
            static_radians: 0.1,
            following_seconds: 0.1,
            max_joint_speed: 2.5,
            load_limited_radians: vec![0.25],
        };
        let runtime_with = |targets: &str| {
            std::fs::write(&model, targets).unwrap();
            policy::build_runtime(&settings, &path, &law, &[-1.0], &[1.0], Some(&robot)).unwrap()
        };
        let feedback = |position, velocity| Feedback {
            positions: vec![position],
            velocities: vec![velocity],
            ..Feedback::default()
        };
        let target = Isometry3::identity();
        let mut positive = runtime_with("5");
        let mut negative = runtime_with("-5");
        for (runtime, position, velocity, expected) in [
            (&mut positive, 0.5, 0.0, 0.6),
            (&mut negative, -0.5, 2.0, -0.75),
        ] {
            let proposed = runtime
                .joint_goal(&feedback(position, velocity), &target)
                .unwrap();
            assert!((proposed[0] - expected).abs() < 1e-12);
        }
        assert_eq!(
            positive.joint_goal(&feedback(0.95, 0.0), &target).unwrap(),
            vec![1.0]
        );
        assert!(negative.joint_goal(&feedback(-1.2, 0.0), &target).is_err());
        for invalid in ["", "0 0", "NaN", "inf"] {
            assert!(
                runtime_with(invalid)
                    .joint_goal(&feedback(0.0, 0.0), &target)
                    .is_err()
            );
        }
    }
}
