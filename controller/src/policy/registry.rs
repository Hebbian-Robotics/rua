use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, ensure};
use hebbian_contracts::PolicyKind;

use super::{LearnedPolicy, TargetLeadLaw, so101};

pub struct ProfileLayout<'a> {
    pub control_group_count: usize,
    pub joint_names: &'a [String],
    pub has_base_poses: bool,
}

pub struct ControlGroupLayout<'a> {
    pub joint_count: usize,
    pub frequency_hertz: f64,
    pub driven_joints: &'a [String],
    pub has_base_pose: bool,
}

/// A named pose policy available to both profile and controller configuration.
pub trait PolicyDefinition: Sync {
    fn name(&self) -> &'static str;

    fn control_frequency_hertz(&self) -> f64;

    fn validate_profile(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()>;

    fn validate_control_group(&self, layout: &ControlGroupLayout<'_>) -> anyhow::Result<()>;

    /// Load independent state for each control loop and each preview.
    fn load(
        &self,
        model: &Path,
        urdf: &Path,
        lead_law: &TargetLeadLaw,
    ) -> anyhow::Result<Box<dyn LearnedPolicy>>;
}

const BUILTINS: &[&dyn PolicyDefinition] = &[&so101::So101PoseV1];
static POLICIES: OnceLock<BTreeMap<PolicyKind, &'static dyn PolicyDefinition>> = OnceLock::new();

/// Register external definitions once before accepting profiles or running controllers.
pub fn install(policies: &'static [&'static dyn PolicyDefinition]) -> anyhow::Result<()> {
    let mut registry = BTreeMap::new();
    for &policy in BUILTINS.iter().chain(policies) {
        let name = policy.name();
        let kind = PolicyKind::try_from(name.to_owned()).map_err(anyhow::Error::msg)?;
        ensure!(
            registry.insert(kind, policy).is_none(),
            "Duplicate pose policy {name:?}"
        );
        let rate = policy.control_frequency_hertz();
        ensure!(
            rate.is_finite() && rate > 0.0,
            "Invalid control frequency for pose policy {name:?}"
        );
    }
    POLICIES
        .set(registry)
        .map_err(|_| anyhow::anyhow!("Pose policies already installed"))
}

pub(crate) fn definition(kind: &PolicyKind) -> anyhow::Result<&'static dyn PolicyDefinition> {
    match POLICIES.get() {
        Some(registry) => registry.get(kind).copied(),
        // WHY: Embedders using the controller without the server can use built-ins directly.
        None => BUILTINS
            .iter()
            .copied()
            .find(|policy| policy.name() == kind.as_str()),
    }
    .with_context(|| format!("Unknown pose policy {kind}"))
}

pub fn profile_frequency_hertz(
    kind: &PolicyKind,
    layout: &ProfileLayout<'_>,
) -> anyhow::Result<f64> {
    let policy = definition(kind)?;
    policy.validate_profile(layout)?;
    Ok(policy.control_frequency_hertz())
}
