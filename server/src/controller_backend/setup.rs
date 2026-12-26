use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, ensure};
use hebbian_contracts::PlantAccess;
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::control_loop::{
    ControlGroupSetup, TrajectoryTracking, validate_group_frequency, validate_group_pacing,
};
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_controller::plant::{NoPhysicsStandIn, Pacing};
use hebbian_rua_server::profile::validate_control_group_names;
use hebbian_rua_simulator::SocketPlant;

use super::{Backend, ControllerPlant, backend_for};
use crate::controller_setup::ConfiguredControlGroup;

pub(crate) type ConfiguredPlant = ControlGroupSetup<Box<dyn ControllerPlant>>;
pub(crate) type ReadyControlGroups = Vec<(ConfiguredPlant, Link)>;

pub(crate) struct PlantOptions {
    pub hardware: bool,
    pub socket_directory: Option<PathBuf>,
    pub plant_lag_seconds: f64,
}

pub(crate) enum PlantStartup<'a> {
    Ready(ReadyControlGroups),
    Hardware(HardwareGroup<'a>),
}

impl PlantOptions {
    pub(crate) fn prepare<'a>(
        &self,
        control_groups: &'a [ConfiguredControlGroup],
        downloaded: bool,
        should_stop: impl Fn() -> bool,
    ) -> anyhow::Result<PlantStartup<'a>> {
        let first = control_groups
            .first()
            .context("At least one control group is required")?;
        validate_control_group_names(
            control_groups
                .iter()
                .map(|control_group| control_group.name.as_str()),
        )?;
        validate_group_frequency(
            control_groups
                .iter()
                .map(|control_group| (control_group.name.as_str(), &control_group.config)),
        )?;
        // ROBOT-SAFETY: Only an explicit request or an assigned backend selects hardware.
        let hardware = self.hardware
            || downloaded
                && control_groups
                    .iter()
                    .any(|control_group| control_group.config.backend.is_some());
        let control = Arc::new(MotionAuthority::new());
        let uses_simulator = |control_group: &ConfiguredControlGroup| {
            control_group.config.simulator_timeouts().is_some()
        };
        if control_groups.iter().any(uses_simulator) {
            ensure!(
                !hardware && control_groups.iter().all(uses_simulator),
                "Control groups with a sim_plant section cannot share a controller with control groups on other plants"
            );
            validate_group_pacing(control_groups.iter().filter_map(|control_group| {
                let timing = control_group.config.simulator_timeouts()?;
                Some((
                    control_group.name.as_str(),
                    Pacing::simulator(timing.real_time),
                ))
            }))?;
            let directory = self.socket_directory.as_deref().context(
                "Control groups on a simulator need --socket-directory for their plant sockets",
            )?;
            return Ok(PlantStartup::Ready(simulator_setups(
                control_groups,
                directory,
                should_stop,
                &control,
            )?));
        }
        if hardware {
            let bindings = HardwareBindings::resolve(control_groups)?;
            // CONSTRAINT: The loop reads every group sequentially before issuing commands.
            let cycle_budget = control_groups
                .iter()
                .map(|group| group.config.cycle_budget())
                .fold(hebbian_contracts::MAX_LIVE_FEEDBACK_AGE, Duration::min);
            return Ok(PlantStartup::Hardware(HardwareGroup {
                report_control_group: first.name.as_str(),
                bindings,
                control,
                read_budget: cycle_budget / u32::try_from(control_groups.len())?,
            }));
        }
        Ok(PlantStartup::Ready(no_physics_setups(
            control_groups,
            self.plant_lag_seconds,
            &control,
        )?))
    }
}

pub(crate) struct HardwareBindings<'a> {
    groups: Vec<(&'a ConfiguredControlGroup, &'static Backend)>,
}

impl<'a> HardwareBindings<'a> {
    // ROBOT-SAFETY: Apply the same checks before replacing a working controller
    // and in the worker before opening any device.
    pub(crate) fn resolve(control_groups: &'a [ConfiguredControlGroup]) -> anyhow::Result<Self> {
        let groups = control_groups
            .iter()
            .map(|control_group| {
                let backend = backend_for(&control_group.config)
                    .and_then(|backend| backend.context("Hardware needs a backend"))
                    .with_context(|| format!("Control group {}", control_group.name.as_str()))?;
                Ok((control_group, backend))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let bindings = Self { groups };
        // ROBOT-SAFETY: An external observer's timing and measurements cannot
        // participate in powered control or collision checks for powered devices.
        ensure!(
            bindings.access() == PlantAccess::ObservationOnly
                || !bindings
                    .groups
                    .iter()
                    .any(|(_, backend)| backend.is_independent_observer()),
            "External observations cannot share a controller with powered devices"
        );
        Ok(bindings)
    }

    pub(crate) fn access(&self) -> PlantAccess {
        if self.groups.iter().any(|(_, backend)| backend.is_powered()) {
            PlantAccess::Commandable
        } else {
            PlantAccess::ObservationOnly
        }
    }
}

pub(crate) struct HardwareGroup<'a> {
    pub report_control_group: &'a str,
    bindings: HardwareBindings<'a>,
    control: Arc<MotionAuthority>,
    read_budget: Duration,
}

impl HardwareGroup<'_> {
    pub(crate) fn open(&self) -> anyhow::Result<ReadyControlGroups> {
        self.bindings
            .groups
            .iter()
            .map(|(control_group, backend)| {
                let plant = backend
                    .open(control_group, self.read_budget)
                    .with_context(|| {
                        format!("Control group {} hardware", control_group.name.as_str())
                    })?;
                control_group_setup(
                    control_group,
                    plant,
                    backend.trajectory_tracking,
                    backend.is_powered(),
                    &self.control,
                )
            })
            .collect()
    }
}

fn control_group_setup(
    control_group: &ConfiguredControlGroup,
    plant: Box<dyn ControllerPlant>,
    tracking: TrajectoryTracking,
    verify_torque: bool,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<(ConfiguredPlant, Link)> {
    let (link, endpoint) = Link::for_controller(&control_group.config, Arc::clone(control));
    let mut setup = ControlGroupSetup::new(
        control_group.name.as_str().to_owned(),
        control_group.config.clone(),
        plant,
        endpoint,
    )
    .with_trajectory_tracking(tracking);
    setup.inspect_startup(verify_torque)?;
    Ok((setup, link))
}

fn simulator_setups(
    control_groups: &[ConfiguredControlGroup],
    directory: &Path,
    should_stop: impl Fn() -> bool,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<ReadyControlGroups> {
    // INVARIANT: Every control group's plant socket exists before the first accept, so a
    // simulator serving several control groups can connect to all of them at once.
    let mut listeners = Vec::new();
    for control_group in control_groups {
        let name = control_group.name.as_str();
        let plant_path = directory.join(format!("{name}.plant.sock"));
        let _ = std::fs::remove_file(&plant_path);
        let listener = UnixListener::bind(&plant_path)
            .with_context(|| format!("Cannot listen on {}", plant_path.display()))?;
        listeners.push((control_group, listener));
    }
    let mut setups = Vec::new();
    for (control_group, listener) in listeners {
        let name = control_group.name.as_str();
        let config = &control_group.config;
        let timeouts = config
            .simulator_timeouts()
            .context("A control group on a simulator needs a sim_plant section")?;
        tracing::info!(control_group = name, "Waiting for the simulator to connect");
        let plant = SocketPlant::accept(
            &listener,
            &config.driven_joints,
            config.joint_count,
            timeouts,
            &should_stop,
        )
        .with_context(|| format!("Control group {name}'s simulator"))?;
        setups.push(control_group_setup(
            control_group,
            Box::new(plant),
            TrajectoryTracking::Unadjusted,
            false,
            control,
        )?);
    }
    Ok(setups)
}

fn no_physics_setups(
    control_groups: &[ConfiguredControlGroup],
    plant_lag_seconds: f64,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<ReadyControlGroups> {
    let mut setups = Vec::new();
    for control_group in control_groups {
        let config = &control_group.config;
        let start: Vec<f64> = config
            .lower_limits
            .iter()
            .zip(&config.upper_limits)
            .map(|(lower, upper)| 0.0_f64.clamp(*lower, *upper))
            .collect();
        let mut plant = NoPhysicsStandIn::at(start, plant_lag_seconds);
        if let Some(gripper) = &config.gripper {
            plant = plant
                .with_gripper(0.0_f64.clamp(gripper.minimum_radians(), gripper.maximum_radians()));
        }
        setups.push(control_group_setup(
            control_group,
            Box::new(plant),
            TrajectoryTracking::Unadjusted,
            false,
            control,
        )?);
    }
    Ok(setups)
}
