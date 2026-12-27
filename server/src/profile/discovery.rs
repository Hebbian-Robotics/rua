use crate::profile::{Driver, RobotProfile, check_motion_rates, load_robot_profile_with_fragments};
use anyhow::{Context, bail, ensure};
use hebbian_rua_so101::discovery::RegisteredController;
use hebbian_rua_so101::registration::{
    BASE_PROFILE, CONTROL_GROUP_NAME, GUARD_HEARTBEAT_TIMEOUT_SECONDS, RegisteredArm,
};
use std::path::Path;

pub fn load_registered_profile(
    registered: &RegisteredController,
    profile_directory: &Path,
) -> anyhow::Result<RobotProfile> {
    let arm = RegisteredArm::load(registered)?;
    let mut profile = load_robot_profile_with_fragments(
        profile_directory,
        BASE_PROFILE,
        arm.profile_fragments(),
    )?;
    profile.name = arm.profile_name();
    profile.control_groups = vec![CONTROL_GROUP_NAME.to_owned()];
    let Driver::Feetech(settings) = &mut profile.driver else {
        bail!("SO-101 base profile must use the Feetech driver")
    };
    arm.configure_bus(settings);
    settings.validate_profile_mapping(
        &profile.control_groups,
        profile.joint_names.len(),
        profile.gripper.is_some(),
    )?;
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
