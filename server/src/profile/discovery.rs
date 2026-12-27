use crate::profile::{RobotProfile, check_motion_rates, load_hardware_profile};
use anyhow::{Context, ensure};
use hebbian_rua_so101::discovery::{ControllerMatch, RegisteredController};
use hebbian_rua_so101::registration::{
    BASE_PROFILE, CONTROL_GROUP_NAME, GUARD_HEARTBEAT_TIMEOUT_SECONDS, RegisteredArm,
};
use hebbian_rua_so101::{So101Profile, selection, settings::FeetechSettings};
use std::path::Path;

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
        let selected = selection::select_connected(&inventory, device)?;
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
