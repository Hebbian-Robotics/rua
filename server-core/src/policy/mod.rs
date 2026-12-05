mod lead_law;
mod reach;
mod runtime;

use std::sync::Arc;

use anyhow::Context;
use hebbian_contracts::{PolicyConfig, PolicyKind};
use nalgebra::Isometry3;

use crate::config::{ControllerConfig, ControllerConfigInput};
use crate::plant::Feedback;
use crate::robot::Robot;

pub(crate) use lead_law::TargetLeadLaw;
pub(crate) use reach::{ActiveReach, ReachStatus};
pub(crate) use runtime::PolicyRuntime;

// ROBOT-SAFETY: Policies propose targets. The controller owns tracking allowances and plant writes.
pub(crate) trait LearnedPolicy: Send {
    fn reset(&mut self);

    fn take_inference_seconds(&mut self) -> f64;

    fn step(
        &mut self,
        feedback: &Feedback,
        tool: &Isometry3<f64>,
        target: &Isometry3<f64>,
    ) -> anyhow::Result<Vec<f64>>;
}

pub(crate) struct ProfileLayout<'a> {
    pub(crate) arm_count: usize,
    pub(crate) joint_names: &'a [String],
    pub(crate) has_base_poses: bool,
}

pub(crate) trait PolicyDefinition: Sync {
    fn control_frequency_hertz(&self) -> f64;

    fn validate_profile(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()>;

    fn validate_arm(&self, input: &ControllerConfigInput) -> anyhow::Result<()>;

    fn load(
        &self,
        config: &ControllerConfig,
        settings: &PolicyConfig,
    ) -> anyhow::Result<Box<dyn LearnedPolicy>>;
}

pub(crate) fn definition(kind: PolicyKind) -> &'static dyn PolicyDefinition {
    match kind {
        PolicyKind::So101PoseV1 => &crate::so101::policy::So101PoseV1,
    }
}

pub(crate) fn build_runtime(
    config: &ControllerConfig,
    robot: Option<&Arc<Robot>>,
) -> anyhow::Result<Option<PolicyRuntime>> {
    let Some(settings) = &config.policy else {
        return Ok(None);
    };
    let robot = robot.context("A policy needs the robot model")?;
    let policy = definition(settings.kind).load(config, settings)?;
    Ok(Some(PolicyRuntime::new(
        policy,
        Arc::clone(robot),
        settings.tool_link.clone(),
    )))
}
