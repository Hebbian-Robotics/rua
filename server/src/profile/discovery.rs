use crate::profile::{RobotProfile, check_motion_rates, load_hardware_profile};
use anyhow::{Context, ensure};
use hebbian_rua_controller::config::ControllerConfigInput;
use hebbian_rua_controller::hardware::profile::{
    DeviceSource, EffortUnit, HardwareProfile, ProfileGroup, ProfileLayout, ResolvedHardware,
};
use hebbian_rua_so101::discovery::{
    ControllerMatch, ControllerSerial, RegisteredController, select_controller,
};
use hebbian_rua_so101::registration::{
    BASE_PROFILE, CONTROL_GROUP_NAME, GUARD_HEARTBEAT_TIMEOUT_SECONDS, RegisteredArm,
};
use hebbian_rua_so101::selection;
use hebbian_rua_so101::{driver::HardwarePlant, settings::FeetechSettings};
use std::path::Path;

#[derive(Debug, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct So101Profile(FeetechSettings);

impl So101Profile {
    pub(crate) fn bind_device(
        input: &mut ControllerConfigInput,
        source: DeviceSource<'_>,
    ) -> anyhow::Result<()> {
        match source {
            DeviceSource::Configured => selection::resolve_configured_usb(input),
            DeviceSource::Assigned { serial, shutdown } => {
                selection::resolve_assigned_usb(input, serial, shutdown)
            }
        }
    }
}

impl HardwareProfile for So101Profile {
    type Driver = HardwarePlant;
    type Settings = serde_json::Value;

    fn validate_layout(layout: &ProfileLayout<'_>) -> anyhow::Result<()> {
        ensure!(
            layout.has_tool_frame,
            "Feetech profiles require a tool_frame"
        );
        ensure!(
            layout.effort_unit == EffortUnit::PercentOfRatedLoad,
            "Feetech effort limits must use percent_of_rated_load"
        );
        Ok(())
    }

    fn validate(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()> {
        self.0.validate_profile_mapping(
            layout.control_groups,
            layout.joint_names.len(),
            layout.has_gripper,
        )
    }

    fn resolve(
        &self,
        group: &ProfileGroup<'_>,
    ) -> anyhow::Result<ResolvedHardware<Self::Settings>> {
        let calibration_root = group.calibration_root.map_or_else(
            hebbian_rua_so101::calibration::lerobot_calibration_root,
            Path::to_owned,
        );
        let calibrated = hebbian_rua_so101::config::calibrated_backend(
            group.gripper_force_fraction,
            &self.0,
            group.name,
            &calibration_root,
        )?;
        Ok(ResolvedHardware {
            settings: calibrated.backend.settings,
            calibrated_limits: Some(calibrated.joint_limits),
        })
    }
}

impl crate::HardwareDiscovery for So101Profile {
    type Profile = Self;
    type Inventory = Vec<ControllerMatch>;

    fn discover(registry: Option<&Path>) -> anyhow::Result<Self::Inventory> {
        selection::discover(registry)
    }

    fn select(
        inventory: Self::Inventory,
        device: Option<&str>,
        profile_directory: &Path,
    ) -> anyhow::Result<RobotProfile> {
        let requested = device.map(ControllerSerial::parse).transpose()?;
        let selected = select_controller(&inventory, requested.as_ref())?;
        let profile = load_registered_profile(&selected, profile_directory)?;
        let settings = profile
            .feetech()
            .context("Selected SO-101 profile has no Feetech settings")?;
        if let Some(path) = selection::install_local_calibration(&selected, settings)? {
            eprintln!("Installed calibration {}", path.display());
        }
        eprintln!(
            "Selected SO-101 {} on {}",
            selected.controller.serial.as_str(),
            selected.controller.port
        );
        Ok(profile)
    }
}

impl RobotProfile {
    #[must_use]
    pub fn feetech(&self) -> Option<&FeetechSettings> {
        self.hardware_profile::<So101Profile>()
            .map(|profile| &profile.0)
    }
}

pub fn load_registered_profile(
    registered: &RegisteredController,
    profile_directory: &Path,
) -> anyhow::Result<RobotProfile> {
    let arm = RegisteredArm::load(registered)?;
    let mut profile = load_hardware_profile::<So101Profile>(
        profile_directory,
        BASE_PROFILE,
        arm.profile_fragments(),
        |settings| {
            arm.configure_bus(&mut settings.0);
            Ok(())
        },
    )?;
    profile.name = arm.profile_name();
    ensure!(
        profile.control_groups == [CONTROL_GROUP_NAME],
        "A registered SO-101 must use the arm control group"
    );
    profile
        .power_settings
        .as_mut()
        .context("SO-101 requires [enable] and [guard]")?
        .guard
        .heartbeat_timeout_seconds = GUARD_HEARTBEAT_TIMEOUT_SECONDS;
    let gripper = profile
        .gripper
        .as_mut()
        .context("SO-101 base profile has no gripper")?;
    gripper.closed_position_radians = arm.gripper().closed_position_radians;
    gripper.open_position_radians = arm.gripper().open_position_radians;
    // ROBOT-SAFETY: An arm's speed cap takes precedence over its policy's default speed.
    let motion = &arm.overrides.motion;
    let trajectory = &arm.overrides.trajectory;
    if let Some(maximum) = motion.max_joint_speed {
        profile.motion.max_joint_speed = maximum;
        profile.motion.default_joint_speed = profile.motion.default_joint_speed.min(maximum);
    }
    if let Some(default) = motion.default_joint_speed {
        profile.motion.default_joint_speed = default;
    }
    ensure!(
        profile.motion.default_joint_speed <= profile.motion.max_joint_speed,
        "default_joint_speed cannot exceed max_joint_speed"
    );
    if let Some(acceleration) = trajectory.acceleration_limit {
        profile.trajectory.acceleration_limit = acceleration;
    }
    if let Some(jerk) = trajectory.jerk_limit {
        profile.trajectory.jerk_limit = jerk;
    }
    check_motion_rates(&profile.motion, &profile.trajectory)?;
    profile.usb_cameras = arm.cameras;
    Ok(profile)
}

#[cfg(test)]
mod tests;
