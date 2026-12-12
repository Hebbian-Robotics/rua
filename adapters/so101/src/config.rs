use anyhow::{Context, ensure};
use hebbian_rua_controller::config::{ControllerConfig, ControllerConfigInput};
use hebbian_so101::config::FeetechConfig;
use serde::Deserialize;

pub const FEETECH_BACKEND_NAME: &str = "feetech";

pub fn settings(input: &ControllerConfigInput) -> anyhow::Result<FeetechConfig> {
    match (&input.feetech, &input.backend) {
        (Some(legacy), None) => serde_json::from_str(legacy.get()),
        (None, Some(backend)) if backend.name == FEETECH_BACKEND_NAME => {
            FeetechConfig::deserialize(&backend.settings)
        }
        _ => anyhow::bail!("This command needs a Feetech backend"),
    }
    .context("Invalid Feetech settings")
}

#[cfg(feature = "host")]
pub fn profile_settings(
    gripper_force_fraction: Option<f64>,
    settings: &hebbian_so101::settings::FeetechSettings,
    arm: &str,
    calibration_root: &std::path::Path,
) -> anyhow::Result<Box<serde_json::value::RawValue>> {
    let bus = hebbian_so101::config::load_arm_config(
        gripper_force_fraction,
        settings,
        arm,
        calibration_root,
    )?;
    Ok(serde_json::value::to_raw_value(&bus)?)
}

#[cfg(feature = "host")]
pub fn resolve_port(
    input: &mut ControllerConfigInput,
    resolve: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    let mut bus = settings(input)?;
    bus.port = resolve(&bus.port)?;
    if let Some(backend) = &mut input.backend {
        backend.settings = serde_json::to_value(bus)?;
    } else {
        input.feetech = Some(serde_json::value::to_raw_value(&bus)?);
    }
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
