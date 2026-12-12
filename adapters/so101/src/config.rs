use anyhow::{Context, ensure};
#[cfg(feature = "host")]
use hebbian_rua_controller::config::BackendConfig;
use hebbian_rua_controller::config::{ControllerConfig, ControllerConfigInput};
use hebbian_so101::config::FeetechConfig;
use serde::Deserialize;

pub const FEETECH_BACKEND_NAME: &str = "feetech";

pub fn settings(input: &ControllerConfigInput) -> anyhow::Result<FeetechConfig> {
    let backend = input
        .backend
        .as_ref()
        .filter(|backend| backend.name == FEETECH_BACKEND_NAME)
        .context("This command needs a Feetech backend")?;
    FeetechConfig::deserialize(&backend.settings).context("Invalid Feetech settings")
}

#[cfg(feature = "host")]
pub fn calibrated_backend(
    gripper_force_fraction: Option<f64>,
    settings: &hebbian_so101::settings::FeetechSettings,
    arm: &str,
    calibration_root: &std::path::Path,
) -> anyhow::Result<BackendConfig> {
    let bus = hebbian_so101::config::load_arm_config(
        gripper_force_fraction,
        settings,
        arm,
        calibration_root,
    )?;
    backend_config(bus)
}

#[cfg(feature = "host")]
fn backend_config(bus: FeetechConfig) -> anyhow::Result<BackendConfig> {
    Ok(BackendConfig {
        name: FEETECH_BACKEND_NAME.to_owned(),
        settings: serde_json::to_value(bus)?,
    })
}

#[cfg(feature = "host")]
pub fn resolve_port(
    input: &mut ControllerConfigInput,
    resolve: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    let mut bus = settings(input)?;
    bus.port = resolve(&bus.port)?;
    input.backend = Some(backend_config(bus)?);
    Ok(())
}

pub(super) fn feetech_settings(config: &ControllerConfig) -> anyhow::Result<FeetechConfig> {
    let bus = settings(config)?;
    ensure!(
        config.enable_checks.is_some(),
        "A Feetech arm requires enable checks"
    );
    ensure!(
        bus.joints.len() == config.joint_count,
        "The Feetech bus needs one motor per joint"
    );
    bus.validate()?;
    Ok(bus)
}
