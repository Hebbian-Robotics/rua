use crate::profile::{Driver, RobotProfile, load_robot_profile_with_fragments};
use anyhow::{Context, bail, ensure};
use hebbian_rua_so101::discovery::RegisteredController;
use hebbian_rua_so101::setup::{ArmSetup, ModelVariant};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ControlGroupMotionOverrides {
    motion: MotionOverrides,
    trajectory: TrajectoryOverrides,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MotionOverrides {
    default_joint_speed: Option<f64>,
    max_joint_speed: Option<f64>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TrajectoryOverrides {
    acceleration_limit: Option<f64>,
    jerk_limit: Option<f64>,
}

fn apply_motion_overrides(path: &Path, profile: &mut RobotProfile) -> anyhow::Result<()> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("Cannot read {}", path.display())),
    };
    let overrides: ControlGroupMotionOverrides =
        toml::from_str(&content).with_context(|| format!("Cannot parse {}", path.display()))?;
    let maximum = overrides
        .motion
        .max_joint_speed
        .unwrap_or(profile.motion.max_joint_speed);
    let default = overrides
        .motion
        .default_joint_speed
        .unwrap_or_else(|| profile.motion.default_joint_speed.min(maximum));
    let acceleration = overrides
        .trajectory
        .acceleration_limit
        .unwrap_or(profile.trajectory.acceleration_limit);
    let jerk = overrides
        .trajectory
        .jerk_limit
        .unwrap_or(profile.trajectory.jerk_limit);
    ensure!(
        [maximum, default, acceleration, jerk]
            .iter()
            .all(|rate| rate.is_finite() && *rate > 0.0),
        "{}: motion rates must be positive and finite",
        path.display(),
    );
    ensure!(
        default <= maximum,
        "{}: default_joint_speed cannot exceed max_joint_speed",
        path.display()
    );
    profile.motion.default_joint_speed = default;
    profile.motion.max_joint_speed = maximum;
    profile.trajectory.acceleration_limit = acceleration;
    profile.trajectory.jerk_limit = jerk;
    Ok(())
}

fn read_optional_settings<T: serde::de::DeserializeOwned + Default>(
    path: &Path,
) -> anyhow::Result<T> {
    match std::fs::read_to_string(path) {
        Ok(content) => {
            toml::from_str(&content).with_context(|| format!("Cannot parse {}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error).with_context(|| format!("Cannot read {}", path.display())),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PowerSettings {
    supply: ServoSupply,
}

#[derive(serde::Deserialize)]
enum ServoSupply {
    #[serde(rename = "5V")]
    FiveVolts,
    #[serde(rename = "12V")]
    TwelveVolts,
}

fn registered_cameras(
    control_group_directory: &Path,
    model_variant: ModelVariant,
) -> anyhow::Result<BTreeMap<String, String>> {
    let model = match model_variant {
        ModelVariant::Stock => "stock",
        ModelVariant::SoftGripperCamera => "soft-gripper-camera",
    };
    let mut cameras = BTreeMap::new();
    if let Some(registry) = control_group_directory.parent().and_then(Path::parent) {
        let mut defaults: BTreeMap<String, BTreeMap<String, String>> =
            read_optional_settings(&registry.join("camera-defaults.toml"))?;
        cameras.extend(defaults.remove(model).unwrap_or_default());
    }
    let overrides: BTreeMap<String, String> =
        read_optional_settings(&control_group_directory.join("cameras.toml"))?;
    cameras.extend(overrides);
    cameras.retain(|_, identity| identity != "none");
    Ok(cameras)
}

pub fn load_registered_profile(
    registered: &RegisteredController,
    profile_directory: &Path,
) -> anyhow::Result<RobotProfile> {
    let setup_path = registered.directory.join("setup.toml");
    let setup =
        ArmSetup::load(&setup_path, registered.controller.serial.as_str()).with_context(|| {
            format!(
                "Cannot load {}; run SO-101 setup for this arm",
                setup_path.display()
            )
        })?;
    setup
        .motor_ids
        .load_named_calibration(&registered.directory.join("calibration.json"))?;
    let mut fragments = Vec::new();
    if matches!(setup.model_variant, ModelVariant::SoftGripperCamera) {
        fragments.push("so101-soft-gripper-camera-assembly");
    }
    let mut profile = load_robot_profile_with_fragments(profile_directory, "so101", &fragments)?;
    apply_motion_overrides(&registered.directory.join("motion.toml"), &mut profile)?;
    profile.usb_cameras = registered_cameras(&registered.directory, setup.model_variant)?;
    profile.name = format!("so101-{}", setup.serial);
    let control_group_name = "arm".to_owned();
    profile.control_groups = vec![control_group_name.clone()];
    let Driver::Feetech(settings) = &mut profile.driver else {
        bail!("SO-101 base profile must use the Feetech driver")
    };
    // WHY: Give native hardware setup time for bounded serial fault cleanup before guard takeover.
    profile
        .power_settings
        .as_mut()
        .context("SO-101 requires [enable] and [guard]")?
        .guard
        .heartbeat_timeout_seconds = 3.0;
    let power: Option<PowerSettings> =
        read_optional_settings(&registered.directory.join("power.toml"))?;
    if let Some(PowerSettings {
        supply: ServoSupply::FiveVolts,
    }) = power
    {
        // ROBOT-SAFETY: Only apply the 5 V ±10% window by explicit selection.
        // A 12 V arm with its servo supply off can also report USB voltage.
        settings.min_voltage_volts = 4.5;
        settings.max_voltage_volts = 5.5;
    }
    settings.ports = [(
        control_group_name.clone(),
        registered.controller.port.clone(),
    )]
    .into();
    settings.calibration_ids =
        [(control_group_name, (&registered.controller.serial).into())].into();
    let (joint_motor_ids, gripper_motor_id) = setup.motor_ids.motor_ids_in_joint_order();
    settings.motor_ids = joint_motor_ids.into();
    settings.gripper_motor_id = Some(gripper_motor_id);
    settings.joint_signs = setup.alignment.joint_signs.into();
    settings.joint_offsets_radians = setup.alignment.joint_offsets_radians.into();
    settings.gripper_sign = setup.alignment.gripper_sign;
    settings.gripper_offset_radians = setup.alignment.gripper_offset_radians;
    settings.validate_profile_mapping(
        &profile.control_groups,
        profile.joint_names.len(),
        profile.gripper.is_some(),
    )?;
    let gripper = profile
        .gripper
        .as_mut()
        .context("SO-101 base profile has no gripper")?;
    gripper.closed_position_radians = setup.gripper.closed_position_radians;
    gripper.open_position_radians = setup.gripper.open_position_radians;
    Ok(profile)
}

#[cfg(test)]
mod tests;
