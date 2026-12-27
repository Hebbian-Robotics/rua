use std::path::Path;

use anyhow::Context;
use hebbian_so101_policy::Model;
use nalgebra::Isometry3;

pub use hebbian_so101_policy::JOINT_COUNT;

use crate::plant::Feedback;
use crate::policy::{
    ControlGroupLayout, LearnedPolicy, PolicyDefinition, ProfileLayout, TargetLeadLaw,
};

pub struct PolicyStep {
    pub action: [f64; JOINT_COUNT],
    pub joint_target: [f64; JOINT_COUNT],
}

pub struct Policy {
    model: Model,
    trained_law: TargetLeadLaw,
}

impl Policy {
    pub fn load(onnx_path: &Path, control_group_urdf: &Path) -> anyhow::Result<Self> {
        let model = Model::load(onnx_path, control_group_urdf)?;
        let training = model.training_lead_law();
        let trained_law = TargetLeadLaw {
            static_radians: training.static_radians,
            following_seconds: training.following_seconds,
            max_joint_speed: training.max_joint_speed,
            load_limited_radians: training.load_limited_radians.to_vec(),
        };
        Ok(Self { model, trained_law })
    }

    pub fn reset(&mut self) {
        self.model.reset();
    }

    pub fn step(
        &mut self,
        positions: &[f64; JOINT_COUNT],
        velocities: &[f64; JOINT_COUNT],
        tool: &Isometry3<f64>,
        target: &Isometry3<f64>,
    ) -> anyhow::Result<PolicyStep> {
        let prediction = self.model.predict(positions, velocities, tool, target)?;
        // ROBOT-SAFETY: Standalone replay applies the trained lead. Live and preview
        // sessions use the controller's matching law in PolicyRuntime.
        let joint_target = std::array::from_fn(|joint| {
            self.trained_law.limit_target(
                joint,
                positions[joint],
                velocities[joint],
                prediction.desired_position[joint],
            )
        });
        Ok(PolicyStep {
            action: prediction.action,
            joint_target,
        })
    }
}

impl LearnedPolicy for Policy {
    fn reset(&mut self) {
        Policy::reset(self);
    }

    fn take_inference_seconds(&mut self) -> f64 {
        self.model.take_inference_seconds()
    }

    fn step(
        &mut self,
        feedback: &Feedback,
        tool: &Isometry3<f64>,
        target: &Isometry3<f64>,
    ) -> anyhow::Result<Vec<f64>> {
        let positions: [f64; JOINT_COUNT] = feedback
            .positions
            .as_slice()
            .try_into()
            .context("The policy needs five measured joints")?;
        let velocities: [f64; JOINT_COUNT] = feedback
            .velocities
            .as_slice()
            .try_into()
            .context("The policy needs five measured velocities")?;
        let prediction = self.model.predict(&positions, &velocities, tool, target)?;
        Ok(prediction.desired_position.to_vec())
    }
}

pub(crate) struct So101PoseV1;

impl PolicyDefinition for So101PoseV1 {
    fn name(&self) -> &'static str {
        "so101_pose_v1"
    }

    fn control_frequency_hertz(&self) -> f64 {
        hebbian_so101_policy::CONTROL_FREQUENCY_HERTZ
    }

    fn validate_profile(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()> {
        hebbian_so101_policy::validate_profile(
            layout.control_group_count,
            layout.joint_names,
            layout.has_base_poses,
        )
    }

    fn validate_control_group(&self, layout: &ControlGroupLayout<'_>) -> anyhow::Result<()> {
        hebbian_so101_policy::validate_control_group(
            layout.joint_count,
            layout.frequency_hertz,
            layout.driven_joints,
            layout.has_base_pose,
        )
    }

    fn load(
        &self,
        model: &Path,
        urdf: &Path,
        lead_law: &TargetLeadLaw,
    ) -> anyhow::Result<Box<dyn LearnedPolicy>> {
        let policy = Policy::load(model, urdf)?;
        policy.trained_law.require_trained_under(lead_law)?;
        Ok(Box::new(policy))
    }
}
