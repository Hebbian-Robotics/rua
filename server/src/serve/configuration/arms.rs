use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_contracts::ControllerDeploymentMode;
use hebbian_rua_controller::config::{BasePose, SimPlantConfig};
use hebbian_rua_controller::control_loop::validate_group_frequency;
use hebbian_rua_server::profile::{self, JointLimitSource, RobotProfile};

use crate::controller_setup::ConfiguredArm;
use crate::serve::write_arm_config;
use crate::so101::SelectionArguments;

// WHY: One arm as the profile resolver reads it: from a robot profile, from
// the arm registry by serial, or from the discovered USB arm.
pub(super) struct ArmConfiguration {
    pub(super) profile: String,
    pub(super) profile_arm: String,
    pub(super) so101_serial: Option<String>,
    pub(super) base_pose: Option<BasePose>,
    pub(super) mirror_so101_serial: Option<String>,
    pub(super) so101_config_directory: Option<PathBuf>,
}

pub(super) struct ArmProfiles<'a> {
    pub(super) profile_directory: &'a Path,
    // WHY: A profile named by a .toml path is a file beside the server's own.
    pub(super) files_directory: &'a Path,
    pub(super) discovered: Option<&'a RobotProfile>,
}

impl ArmProfiles<'_> {
    fn load<'a>(
        &'a self,
        arm: &ArmConfiguration,
    ) -> anyhow::Result<std::borrow::Cow<'a, RobotProfile>> {
        if arm.profile == "auto" {
            return self
                .discovered
                .map(std::borrow::Cow::Borrowed)
                .context("An explicit server config needs a named robot profile for each arm");
        }
        let reference = Path::new(&arm.profile);
        let profile_name = if reference
            .extension()
            .is_some_and(|extension| extension == "toml")
        {
            ensure!(
                reference.is_relative()
                    && reference
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_))),
                "A profile file must be inside the server's files directory"
            );
            self.files_directory
                .join(reference)
                .to_string_lossy()
                .into_owned()
        } else {
            arm.profile.clone()
        };
        SelectionArguments::default()
            .load_profile(&profile_name, self.profile_directory, false, None)
            .map(std::borrow::Cow::Owned)
    }
}

fn resolve_arm_profile<'a>(
    arm: &'a ArmConfiguration,
    profiles: &'a ArmProfiles<'_>,
    registry_calibration: &Path,
) -> anyhow::Result<(std::borrow::Cow<'a, RobotProfile>, &'a str, PathBuf)> {
    let local_calibration = hebbian_rua_so101::calibration::lerobot_calibration_root();
    if let Some(serial) = &arm.so101_serial {
        let selection = SelectionArguments {
            so101_serial: Some(serial.clone()),
            so101_config_directory: arm.so101_config_directory.clone(),
        };
        let robot = selection.registered_remote_profile(
            profiles.profile_directory,
            registry_calibration,
            None,
        )?;
        return Ok((
            std::borrow::Cow::Owned(robot),
            "arm",
            registry_calibration.to_path_buf(),
        ));
    }
    Ok((
        profiles.load(arm)?,
        arm.profile_arm.as_str(),
        local_calibration,
    ))
}

// WHY: What drives an arm's joints decides its joint limits and backend.
#[derive(Clone)]
pub(super) enum ArmPlant {
    Hardware,
    Remote,
    Simulator(SimPlantConfig),
    StandIn,
}

impl ArmPlant {
    pub(super) fn of(deployment: &ControllerDeploymentMode, simulator: &SimulatorTimeouts) -> Self {
        match deployment {
            ControllerDeploymentMode::Hardware => Self::Hardware,
            ControllerDeploymentMode::Remote { .. } => Self::Remote,
            ControllerDeploymentMode::StandIn => Self::StandIn,
            ControllerDeploymentMode::Simulator => Self::Simulator(SimPlantConfig {
                connect_timeout_seconds: simulator.connect_seconds,
                reply_timeout_seconds: simulator.reply_seconds,
                real_time: true,
            }),
        }
    }

    pub(super) fn drives_hardware(&self) -> bool {
        matches!(self, Self::Hardware | Self::Remote)
    }
}

#[derive(Clone, Copy)]
pub(super) struct SimulatorTimeouts {
    pub(super) connect_seconds: f64,
    pub(super) reply_seconds: f64,
}

// WHY: An arm named only by its adapter serial is built from the arm registry,
// so installing a different physical arm needs no server.json entry.
pub(super) struct RegisteredArms {
    pub(super) profile_directory: PathBuf,
    pub(super) trace_directory: PathBuf,
    // WHY: None uses the server's configured SO-101 registry checkout.
    pub(super) registry_directory: Option<PathBuf>,
    pub(super) plant: ArmPlant,
}

impl RegisteredArms {
    pub(super) fn build(
        &self,
        name: &str,
        serial: &hebbian_contracts::AdapterSerial,
        base_pose: Option<BasePose>,
        work_directory: &Path,
    ) -> anyhow::Result<ConfiguredArm> {
        let arm = ArmConfiguration {
            profile: String::new(),
            profile_arm: String::new(),
            so101_serial: Some(serial.to_string()),
            base_pose,
            mirror_so101_serial: None,
            so101_config_directory: self.registry_directory.clone(),
        };
        let profiles = ArmProfiles {
            profile_directory: &self.profile_directory,
            files_directory: &self.profile_directory,
            discovered: None,
        };
        configured_arm(
            name,
            &arm,
            &self.plant,
            &profiles,
            work_directory,
            &self.trace_directory,
        )
        .with_context(|| format!("Registered arm {serial}"))
    }
}

pub(super) fn configured_arm(
    name: &str,
    arm: &ArmConfiguration,
    plant: &ArmPlant,
    profiles: &ArmProfiles<'_>,
    work_directory: &Path,
    trace_directory: &Path,
) -> anyhow::Result<ConfiguredArm> {
    let registry_calibration = work_directory.join("registered-calibration").join(name);
    let (robot, profile_arm, calibration_root) =
        resolve_arm_profile(arm, profiles, &registry_calibration)?;
    let joint_limits = match plant {
        ArmPlant::Hardware | ArmPlant::Remote => JointLimitSource::Calibration,
        ArmPlant::Simulator(_) | ArmPlant::StandIn => JointLimitSource::Urdf,
    };
    let mut input =
        profile::controller_config_input(&robot, profile_arm, joint_limits, &calibration_root)?;
    if arm.so101_serial.is_none()
        && (arm.mirror_so101_serial.is_some() || arm.so101_config_directory.is_some())
    {
        ensure!(
            matches!(plant, ArmPlant::Simulator(_) | ArmPlant::StandIn),
            "Only simulator and stand-in arms can mirror SO-101 calibration"
        );
        let selection = SelectionArguments {
            so101_config_directory: arm.so101_config_directory.clone(),
            so101_serial: arm.mirror_so101_serial.clone(),
        };
        if let Some(limits) = selection.mirrored_arm_joint_limits(
            &robot,
            profiles.profile_directory,
            &work_directory.join("calibration"),
        )? {
            input.lower_limits = limits.iter().map(|(lower, _)| *lower).collect();
            input.upper_limits = limits.iter().map(|(_, upper)| *upper).collect();
        }
    }
    let uses_local_hardware = matches!(plant, ArmPlant::Hardware);
    if uses_local_hardware {
        if let Some(serial) = &arm.so101_serial {
            // WHY: Resolve only after this arm is selected and its controller process starts.
            hebbian_rua_so101::config::resolve_port(&mut input, |_| {
                crate::controller_setup::assigned_usb_reference(serial)
            })?;
        }
        ensure!(
            input.backend.is_some(),
            "A hardware group needs a hardware backend in each arm profile"
        );
    }
    if let ArmPlant::Simulator(simulator) = plant {
        input.sim_plant = Some(simulator.clone());
    }
    if let Some(base_pose) = arm.base_pose {
        ensure!(
            base_pose
                .position_meters
                .iter()
                .all(|coordinate| coordinate.is_finite())
                && base_pose.yaw_radians.is_finite(),
            "Arm {name} needs a finite base pose"
        );
        input.base_pose = Some(base_pose);
    }
    input.trace_directory = trace_directory.to_string_lossy().into_owned();
    let mut configured = write_arm_config(name, work_directory, input, uses_local_hardware)?;
    configured.adapter_serial = arm
        .so101_serial
        .clone()
        .map(hebbian_contracts::AdapterSerial::try_from)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    Ok(configured)
}

pub(super) fn validate_controller_arms(name: &str, arms: &[ConfiguredArm]) -> anyhow::Result<()> {
    for arm in arms {
        ensure!(
            arms.len() == 1
                || (arm.config.base_pose.is_some() && arm.config.self_collision.is_some()),
            "Controller {name}, arm {}: a multi-arm controller needs a base pose and collision model for each arm",
            arm.name.as_str()
        );
    }
    validate_group_frequency(arms.iter().map(|arm| (arm.name.as_str(), &arm.config)))
        .with_context(|| format!("Controller {name}"))?;
    Ok(())
}
