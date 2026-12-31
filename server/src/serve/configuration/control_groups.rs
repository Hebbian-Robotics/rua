use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_contracts::{AdapterSerial, ControllerDeploymentMode, PlantAccess, So101Enrollment};
use hebbian_rua_controller::config::{BasePose, ControllerConfigInput, SimPlantConfig};
use hebbian_rua_controller::control_loop::validate_control_group_configs;
use hebbian_rua_server::profile::{self, JointLimitSource, RobotProfile};

use crate::controller_setup::ConfiguredControlGroup;
use crate::serve::write_control_group_config;
use crate::so101::RegisteredArmSelection;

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

pub(super) struct ControlGroupBuilder {
    pub(super) profile_directory: PathBuf,
    pub(super) trace_directory: PathBuf,
    pub(super) plant: ControlGroupPlant,
}

impl ControlGroupBuilder {
    pub(super) fn build_paired_so101(
        &self,
        name: &str,
        arm: &So101Enrollment,
        work_directory: &Path,
    ) -> anyhow::Result<ConfiguredControlGroup> {
        ensure!(
            matches!(self.plant, ControlGroupPlant::Remote),
            "Paired SO-101 arms require a remote controller"
        );
        let input = crate::so101::paired_configuration(arm, &self.profile_directory)?;
        self.write(name, input, None, Some(arm.serial.clone()), work_directory)
    }

    pub(super) fn build_registered(
        &self,
        name: &str,
        serial: &AdapterSerial,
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
        let selection = RegisteredArmSelection {
            serial: serial.as_str(),
            registry_directory: None,
        };
        let mut input = selection.configuration(&self.profile_directory)?;
        if matches!(self.plant, ControlGroupPlant::Hardware) {
            // WHY: Resolve the local port only when this controller starts.
            hebbian_rua_so101::selection::assign_usb(&mut input, serial.as_str())?;
        }
        self.write(name, input, base_pose, Some(serial.clone()), work_directory)
            .with_context(|| format!("Registered control group {serial}"))
    }

    pub(super) fn build_profile(
        &self,
        name: &str,
        robot: &RobotProfile,
        profile_group: &str,
        base_pose: Option<BasePose>,
        mirror_serial: Option<&AdapterSerial>,
        work_directory: &Path,
    ) -> anyhow::Result<ConfiguredControlGroup> {
        let (joint_limits, serial) = match self.plant {
            ControlGroupPlant::Hardware | ControlGroupPlant::Remote => {
                ensure!(
                    mirror_serial.is_none(),
                    "Only simulator and stand-in arms can mirror SO-101 calibration"
                );
                (
                    JointLimitSource::Calibration,
                    robot.adapter_serial(profile_group)?,
                )
            }
            ControlGroupPlant::Simulator(_) | ControlGroupPlant::StandIn => {
                (JointLimitSource::Urdf, None)
            }
        };
        let mut input = profile::controller_config_input(robot, profile_group, joint_limits, None)?;
        if let Some(serial) = mirror_serial {
            let selection = RegisteredArmSelection {
                serial: serial.as_str(),
                registry_directory: None,
            };
            (input.lower_limits, input.upper_limits) = selection
                .mirrored_arm_joint_limits(robot, &self.profile_directory)?
                .into_iter()
                .unzip();
        }
        self.write(name, input, base_pose, serial, work_directory)
    }

    fn write(
        &self,
        name: &str,
        mut input: ControllerConfigInput,
        base_pose: Option<BasePose>,
        serial: Option<AdapterSerial>,
        work_directory: &Path,
    ) -> anyhow::Result<ConfiguredControlGroup> {
        if let ControlGroupPlant::Simulator(simulator) = &self.plant {
            input.sim_plant = Some(simulator.clone());
        }
        if let Some(base_pose) = base_pose {
            ensure!(
                base_pose.is_finite(),
                "Control group {name} needs a finite base pose"
            );
            input.base_pose = Some(base_pose);
        }
        input.trace_directory = self.trace_directory.to_string_lossy().into_owned();
        let mut configured = write_control_group_config(name, work_directory, input)?;
        configured.adapter_serial = serial;
        Ok(configured)
    }
}

pub(super) fn validate_controller_members(
    name: &str,
    plant: &ControlGroupPlant,
    control_groups: &[ConfiguredControlGroup],
) -> anyhow::Result<()> {
    crate::controller_setup::validate_adapter_assignments(control_groups)?;
    // ROBOT-SAFETY: A stand-in can command an observer profile. A remote controller
    // can run a different backend build. Only local observers prove the whole loop is passive.
    let observers_only = match plant {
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
                if crate::controller_backend::plant_access(&group.config)
                    == PlantAccess::Commandable
                {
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
                control_group.config.has_group_clearance(),
                "Controller {name}, control group {}: a multi-group controller needs a base pose and collision model for each control group unless all are local read-only devices",
                control_group.name.as_str()
            );
        }
    }
    validate_control_group_configs(
        control_groups
            .iter()
            .map(|control_group| (control_group.name.as_str(), &control_group.config)),
    )
    .with_context(|| format!("Controller {name}"))?;
    // WHY: Verify the virtual odometry axes cannot move the chassis collision
    // geometry before a managed change replaces a working controller.
    if let Some(base) = control_groups
        .iter()
        .find(|group| group.config.is_planar_base())
    {
        hebbian_rua_controller::planning::Planner::for_control_group(&base.config)
            .with_context(|| format!("Controller {name}, planar base {}", base.name.as_str()))?;
    }
    Ok(())
}
