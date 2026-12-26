mod lead_law;
mod reach;
mod runtime;
#[cfg(feature = "host")]
pub mod so101;

use std::path::Path;
use std::sync::Arc;

#[cfg(feature = "host")]
use anyhow::Context;
use hebbian_contracts::PolicyConfig;
#[cfg(feature = "host")]
use hebbian_contracts::PolicyKind;
use nalgebra::Isometry3;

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

#[cfg(feature = "host")]
pub(crate) struct ProfileLayout<'a> {
    pub(crate) control_group_count: usize,
    pub(crate) joint_names: &'a [String],
    pub(crate) has_base_poses: bool,
}

#[cfg(feature = "host")]
pub(crate) struct ControlGroupLayout<'a> {
    pub(crate) joint_count: usize,
    pub(crate) frequency_hertz: f64,
    pub(crate) driven_joints: &'a [String],
    pub(crate) has_base_pose: bool,
}

#[cfg(feature = "host")]
pub(crate) trait PolicyDefinition: Sync {
    fn control_frequency_hertz(&self) -> f64;

    fn validate_profile(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()>;

    fn validate_control_group(&self, layout: &ControlGroupLayout<'_>) -> anyhow::Result<()>;
}

#[cfg(feature = "host")]
pub(crate) fn definition(kind: PolicyKind) -> &'static dyn PolicyDefinition {
    match kind {
        PolicyKind::So101PoseV1 => &so101::So101PoseV1,
    }
}

#[cfg(feature = "host")]
pub fn profile_frequency_hertz(
    kind: PolicyKind,
    control_group_count: usize,
    joint_names: &[String],
    has_base_poses: bool,
) -> anyhow::Result<f64> {
    let policy = definition(kind);
    policy.validate_profile(&ProfileLayout {
        control_group_count,
        joint_names,
        has_base_poses,
    })?;
    Ok(policy.control_frequency_hertz())
}

#[cfg(feature = "host")]
pub(crate) fn build_runtime(
    settings: &PolicyConfig,
    urdf: &Path,
    lead_law: &TargetLeadLaw,
    lower_limits: &[f64],
    upper_limits: &[f64],
    robot: Option<&Arc<Robot>>,
) -> anyhow::Result<PolicyRuntime> {
    let robot = robot.context("A policy needs the robot model")?;
    let policy = match settings.kind {
        PolicyKind::So101PoseV1 => so101::load(Path::new(&settings.onnx), urdf, lead_law)?,
    };
    PolicyRuntime::new(
        policy,
        Arc::clone(robot),
        settings.tool_link.clone(),
        lower_limits,
        upper_limits,
    )
}

#[cfg(not(feature = "host"))]
pub(crate) fn build_runtime(
    _settings: &PolicyConfig,
    _urdf: &Path,
    _lead_law: &TargetLeadLaw,
    _lower_limits: &[f64],
    _upper_limits: &[f64],
    _robot: Option<&Arc<Robot>>,
) -> anyhow::Result<PolicyRuntime> {
    anyhow::bail!("Learned policy inference is unavailable in this build")
}
