mod lead_law;
mod reach;
mod runtime;

use std::sync::Arc;

use anyhow::Context;
use hebbian_contracts::{PolicyConfig, PolicyKind};
use nalgebra::Isometry3;

use crate::config::ControllerConfig;
use crate::plant::Feedback;
use crate::robot::Robot;

pub(crate) use lead_law::TargetLeadLaw;
pub(crate) use reach::{ActiveReach, ReachStatus};
pub(crate) use runtime::PolicyRuntime;

// INVARIANT: One joint target and one tracking-allowance speed per driven arm joint. The
// shared runtime clamps the targets to the joint limits before the control loop sees them.
pub(crate) struct PolicyStep {
    pub(crate) joint_target: Vec<f64>,
    pub(crate) allowance_speeds: Vec<f64>,
}

/// A loaded learned policy. It owns its model, its feedback encoding and its output decoding;
/// the shared runtime and control loop own limiting, completion, safety checks and plant writes.
pub(crate) trait LearnedPolicy: Send {
    fn reset(&mut self);

    /// The inference time since the last call, for the cycle's timing record.
    fn take_inference_seconds(&mut self) -> f64;

    fn step(
        &mut self,
        feedback: &Feedback,
        tool: &Isometry3<f64>,
        target: &Isometry3<f64>,
    ) -> anyhow::Result<PolicyStep>;
}

/// What a profile resolves to, as far as a policy's restrictions on it are concerned.
pub(crate) struct ProfileLayout<'a> {
    pub(crate) arm_count: usize,
    pub(crate) joint_names: &'a [String],
    pub(crate) has_base_poses: bool,
}

/// What one policy implementation requires of the arm it drives, and how to load it.
pub(crate) trait PolicyDefinition: Sync {
    fn control_frequency_hertz(&self) -> f64;

    fn validate_profile(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()>;

    /// Refuses an arm whose joint count or control rate the policy was not made for.
    fn validate_arm(&self, joint_count: usize, frequency_hertz: f64) -> anyhow::Result<()>;

    /// Loads the model and checks it against the station's configuration.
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

/// The learned runtime for the arm's selected policy, or `None` when it has none.
pub(crate) fn build_runtime(
    config: &ControllerConfig,
    robot: Option<&Arc<Robot>>,
) -> anyhow::Result<Option<PolicyRuntime>> {
    let Some(settings) = &config.policy else {
        return Ok(None);
    };
    let policy = definition(settings.kind).load(config, settings)?;
    Ok(Some(PolicyRuntime::new(
        policy,
        Arc::clone(robot.context("A policy needs the robot model")?),
        settings.tool_link.clone(),
    )))
}
