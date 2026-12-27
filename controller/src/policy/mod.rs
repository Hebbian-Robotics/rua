mod lead_law;
mod reach;
#[cfg(feature = "host")]
mod registry;
mod runtime;
#[cfg(feature = "host")]
pub(crate) use registry::definition;
#[cfg(feature = "host")]
pub use registry::{
    ControlGroupLayout, PolicyDefinition, ProfileLayout, install, profile_frequency_hertz,
};
#[cfg(feature = "host")]
pub mod so101;

use std::path::Path;
use std::sync::Arc;

#[cfg(feature = "host")]
use anyhow::Context;
use hebbian_contracts::PolicyConfig;
use nalgebra::Isometry3;

use crate::plant::Feedback;
use crate::robot::Robot;

pub use lead_law::TargetLeadLaw;
pub(crate) use reach::{ActiveReach, ReachStatus};
pub(crate) use runtime::PolicyRuntime;

// ROBOT-SAFETY: Policies propose targets. The controller owns tracking allowances and plant writes.
/// One inference session for a control loop or an independent preview.
pub trait LearnedPolicy: Send {
    fn reset(&mut self);

    fn take_inference_seconds(&mut self) -> f64 {
        0.0
    }

    /// Propose one absolute angle in radians per joint in feedback order.
    fn step(
        &mut self,
        feedback: &Feedback,
        tool: &Isometry3<f64>,
        target: &Isometry3<f64>,
    ) -> anyhow::Result<Vec<f64>>;
}

pub(crate) fn configured_runtime(
    config: &crate::config::ControllerConfig,
    settings: &PolicyConfig,
    lead_law: &TargetLeadLaw,
    robot: Option<&Arc<Robot>>,
) -> anyhow::Result<PolicyRuntime> {
    build_runtime(
        settings,
        Path::new(&config.urdf),
        lead_law,
        &config.lower_limits,
        &config.upper_limits,
        robot,
    )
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
    let policy = definition(&settings.kind)?.load(Path::new(&settings.onnx), urdf, lead_law)?;
    PolicyRuntime::new(
        policy,
        Arc::clone(robot),
        settings.tool_link.clone(),
        lead_law.clone(),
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

#[cfg(test)]
#[cfg(feature = "host")]
pub(crate) fn test_policy_config(kind: &str) -> PolicyConfig {
    PolicyConfig {
        kind: hebbian_contracts::PolicyKind::try_from(kind.to_owned()).unwrap(),
        onnx: "unused.onnx".into(),
        stall_seconds: 0.25,
        tool_link: "tool".into(),
        reach_deadline_seconds: 8.0,
        settle_dwell_seconds: 0.1,
        settled_velocity_radians_per_second: 0.15,
        preview_lag_seconds: 0.05,
        position_tolerance_meters: 0.02,
        orientation_tolerance_radians: 0.1,
    }
}
