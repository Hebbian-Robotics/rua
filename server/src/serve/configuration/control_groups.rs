use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_contracts::{ControllerDeploymentMode, PlantAccess};
use hebbian_rua_controller::config::{BasePose, SimPlantConfig};
use hebbian_rua_controller::control_loop::validate_group_frequency;
use hebbian_rua_server::profile::{self, JointLimitSource, RobotProfile};

use crate::controller_setup::ConfiguredControlGroup;
use crate::serve::write_control_group_config;
use crate::so101::SelectionArguments;

pub(super) struct ControlGroupResolutionInput {
    pub(super) profile: String,
    pub(super) profile_control_group: String,
    pub(super) so101_serial: Option<String>,
    pub(super) base_pose: Option<BasePose>,
    pub(super) mirror_so101_serial: Option<String>,
    pub(super) so101_config_directory: Option<PathBuf>,
}

pub(super) struct ControlGroupProfiles<'a> {
    pub(super) profile_directory: &'a Path,
    pub(super) relative_profile_base_directory: &'a Path,
    pub(super) discovered: Option<&'a RobotProfile>,
}

impl ControlGroupProfiles<'_> {
    fn load<'a>(
        &'a self,
        control_group: &ControlGroupResolutionInput,
    ) -> anyhow::Result<std::borrow::Cow<'a, RobotProfile>> {
        if control_group.profile == "auto" {
            return self.discovered.map(std::borrow::Cow::Borrowed).context(
                "An explicit server config needs a named robot profile for each control group",
            );
        }
        let reference = Path::new(&control_group.profile);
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
            self.relative_profile_base_directory
                .join(reference)
                .to_string_lossy()
                .into_owned()
        } else {
            control_group.profile.clone()
        };
        SelectionArguments::default()
            .load_profile(&profile_name, self.profile_directory)
            .map(std::borrow::Cow::Owned)
    }
}

#[derive(Clone)]
pub(super) enum ControlGroupPlant {
    Hardware,
    Remote,
    Simulator(SimPlantConfig),
    StandIn,
}

impl ControlGroupPlant {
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
}

#[derive(Clone, Copy)]
pub(super) struct SimulatorTimeouts {
    pub(super) connect_seconds: f64,
    pub(super) reply_seconds: f64,
}

// WHY: A USB adapter serial selects an arm from the SO-101 registry,
// so installing a different physical arm needs no server.json entry.
pub(super) struct RegisteredControlGroupBuilder {
    pub(super) profile_directory: PathBuf,
    pub(super) trace_directory: PathBuf,
    pub(super) registry_directory_override: Option<PathBuf>,
    pub(super) plant: ControlGroupPlant,
}

impl RegisteredControlGroupBuilder {
    pub(super) fn build(
        &self,
        name: &str,
        serial: &hebbian_contracts::AdapterSerial,
        base_pose: Option<BasePose>,
        work_directory: &Path,
    ) -> anyhow::Result<ConfiguredControlGroup> {
        ensure!(
            matches!(
                self.plant,
                ControlGroupPlant::Hardware | ControlGroupPlant::Remote
            ),
            "Registered control groups need a hardware or remote controller"
        );
        let control_group = ControlGroupResolutionInput {
            profile: String::new(),
            profile_control_group: String::new(),
            so101_serial: Some(serial.to_string()),
            base_pose,
            mirror_so101_serial: None,
            so101_config_directory: self.registry_directory_override.clone(),
        };
        let profiles = ControlGroupProfiles {
            profile_directory: &self.profile_directory,
            relative_profile_base_directory: &self.profile_directory,
            discovered: None,
        };
        configured_control_group(
            name,
            &control_group,
            &self.plant,
            &profiles,
            work_directory,
            &self.trace_directory,
        )
        .with_context(|| format!("Registered control group {serial}"))
    }
}

pub(super) fn configured_control_group(
    name: &str,
    control_group: &ControlGroupResolutionInput,
    plant: &ControlGroupPlant,
    profiles: &ControlGroupProfiles<'_>,
    work_directory: &Path,
    trace_directory: &Path,
) -> anyhow::Result<ConfiguredControlGroup> {
    let joint_limits = match plant {
        ControlGroupPlant::Hardware | ControlGroupPlant::Remote => JointLimitSource::Calibration,
        ControlGroupPlant::Simulator(_) | ControlGroupPlant::StandIn => JointLimitSource::Urdf,
    };
    let mut input = if let Some(serial) = &control_group.so101_serial {
        let selection = SelectionArguments {
            so101_serial: Some(serial.clone()),
            so101_config_directory: control_group.so101_config_directory.clone(),
        };
        let (robot, snapshot) = selection.registered_remote_profile(profiles.profile_directory)?;
        profile::controller_config_input(&robot, "arm", joint_limits, snapshot.path())?
    } else {
        let robot = profiles.load(control_group)?;
        let mut input = profile::controller_config_input(
            &robot,
            &control_group.profile_control_group,
            joint_limits,
            &hebbian_rua_so101::calibration::lerobot_calibration_root(),
        )?;
        if control_group.mirror_so101_serial.is_some()
            || control_group.so101_config_directory.is_some()
        {
            ensure!(
                matches!(
                    plant,
                    ControlGroupPlant::Simulator(_) | ControlGroupPlant::StandIn
                ),
                "Only simulator and stand-in arms can mirror SO-101 calibration"
            );
            let selection = SelectionArguments {
                so101_config_directory: control_group.so101_config_directory.clone(),
                so101_serial: control_group.mirror_so101_serial.clone(),
            };
            if let Some(limits) =
                selection.mirrored_arm_joint_limits(&robot, profiles.profile_directory)?
            {
                input.lower_limits = limits.iter().map(|(lower, _)| *lower).collect();
                input.upper_limits = limits.iter().map(|(_, upper)| *upper).collect();
            }
        }
        input
    };
    if matches!(plant, ControlGroupPlant::Hardware)
        && let Some(serial) = &control_group.so101_serial
    {
        // WHY: Resolve only after this control group is selected and its controller process starts.
        hebbian_rua_so101::config::resolve_port(&mut input, |_| {
            crate::controller_setup::assigned_usb_reference(serial)
        })?;
    }
    if let ControlGroupPlant::Simulator(simulator) = plant {
        input.sim_plant = Some(simulator.clone());
    }
    if let Some(base_pose) = control_group.base_pose {
        ensure!(
            base_pose
                .position_meters
                .iter()
                .all(|coordinate| coordinate.is_finite())
                && base_pose.yaw_radians.is_finite(),
            "Control group {name} needs a finite base pose"
        );
        input.base_pose = Some(base_pose);
    }
    input.trace_directory = trace_directory.to_string_lossy().into_owned();
    let mut configured = write_control_group_config(name, work_directory, input)?;
    configured.adapter_serial = control_group
        .so101_serial
        .clone()
        .map(hebbian_contracts::AdapterSerial::try_from)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    Ok(configured)
}

pub(super) fn validate_controller_members(
    name: &str,
    plant: &ControlGroupPlant,
    control_groups: &[ConfiguredControlGroup],
) -> anyhow::Result<()> {
    // ROBOT-SAFETY: A stand-in can command an observer profile. A remote controller
    // can run a different backend build. Only local observers prove the whole loop is passive.
    let observers_only =
        match plant {
            ControlGroupPlant::Hardware => {
                crate::controller_backend::HardwareBindings::resolve(control_groups)
                    .with_context(|| format!("Controller {name}"))?
                    .access()
                    == PlantAccess::ObservationOnly
            }
            ControlGroupPlant::StandIn
            | ControlGroupPlant::Simulator(_)
            | ControlGroupPlant::Remote => {
                for group in control_groups {
                    if group.config.backend.as_ref().is_some_and(|backend| {
                        backend.name == hebbian_rua_so101::FEETECH_BACKEND_NAME
                    }) {
                        crate::controller_backend::validate_backend(&group.config).with_context(
                            || format!("Invalid config for control group {}", group.name.as_str()),
                        )?;
                    }
                }
                false
            }
        };
    if control_groups.len() > 1 && !observers_only {
        for control_group in control_groups {
            ensure!(
                control_group.config.base_pose.is_some()
                    && control_group.config.self_collision.is_some(),
                "Controller {name}, control group {}: a multi-group controller needs a base pose and collision model for each control group unless all are local read-only devices",
                control_group.name.as_str()
            );
        }
    }
    validate_group_frequency(
        control_groups
            .iter()
            .map(|control_group| (control_group.name.as_str(), &control_group.config)),
    )
    .with_context(|| format!("Controller {name}"))?;
    Ok(())
}
