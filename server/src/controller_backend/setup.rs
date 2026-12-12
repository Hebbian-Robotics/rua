use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, ensure};
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::control_loop::{
    ArmSetup, TrajectoryTracking, validate_group_frequency, validate_group_pacing,
};
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_controller::plant::{NoPhysicsStandIn, Pacing};
use hebbian_rua_server::profile::validate_arm_names;
use hebbian_rua_simulator::SocketPlant;

use super::{Backend, ControllerPlant, backend_for};
use crate::controller_setup::ConfiguredArm;

pub(crate) type ControllerArm = ArmSetup<Box<dyn ControllerPlant>>;
pub(crate) type ReadyArms = Vec<(ControllerArm, Link)>;

pub(crate) struct PlantOptions {
    pub hardware: bool,
    pub socket_directory: Option<PathBuf>,
    pub plant_lag_seconds: f64,
}

pub(crate) enum PlantStartup<'a> {
    Ready(ReadyArms),
    Hardware(HardwareGroup<'a>),
}

impl PlantOptions {
    pub(crate) fn prepare<'a>(
        &self,
        arms: &'a [ConfiguredArm],
        downloaded: bool,
        should_stop: impl Fn() -> bool,
    ) -> anyhow::Result<PlantStartup<'a>> {
        let first = arms.first().context("At least one arm is required")?;
        validate_arm_names(arms.iter().map(|arm| arm.name.as_str()))?;
        validate_group_frequency(arms.iter().map(|arm| (arm.name.as_str(), &arm.config)))?;
        // ROBOT-SAFETY: Only an explicit request or an assigned backend selects hardware.
        let hardware =
            self.hardware || downloaded && arms.iter().any(|arm| arm.config.backend.is_some());
        let control = Arc::new(MotionAuthority::new());
        let uses_simulator = |arm: &ConfiguredArm| arm.config.simulator_timeouts().is_some();
        if arms.iter().any(uses_simulator) {
            ensure!(
                !hardware && arms.iter().all(uses_simulator),
                "Arms with a sim_plant section cannot share a controller with arms on other plants"
            );
            validate_group_pacing(arms.iter().filter_map(|arm| {
                let timing = arm.config.simulator_timeouts()?;
                Some((arm.name.as_str(), Pacing::simulator(timing.real_time)))
            }))?;
            let directory = self
                .socket_directory
                .as_deref()
                .context("Arms on a simulator need --socket-directory for their plant sockets")?;
            return Ok(PlantStartup::Ready(simulator_setups(
                arms,
                directory,
                should_stop,
                &control,
            )?));
        }
        if hardware {
            // ROBOT-SAFETY: Validate the whole group before opening a bus or controller session.
            let bindings = arms
                .iter()
                .map(|arm| {
                    let backend = backend_for(&arm.config)
                        .and_then(|backend| backend.context("Hardware needs a backend"))
                        .with_context(|| format!("Arm {}", arm.name.as_str()))?;
                    Ok((arm, backend))
                })
                .collect::<anyhow::Result<_>>()?;
            return Ok(PlantStartup::Hardware(HardwareGroup {
                report_arm: first.name.as_str(),
                bindings,
                control,
            }));
        }
        Ok(PlantStartup::Ready(no_physics_setups(
            arms,
            self.plant_lag_seconds,
            &control,
        )?))
    }
}

pub(crate) struct HardwareGroup<'a> {
    pub report_arm: &'a str,
    bindings: Vec<(&'a ConfiguredArm, &'static Backend)>,
    control: Arc<MotionAuthority>,
}

impl HardwareGroup<'_> {
    pub(crate) fn open(&self) -> anyhow::Result<ReadyArms> {
        self.bindings
            .iter()
            .map(|(arm, backend)| {
                let plant = backend
                    .open(&arm.config, &arm.config_path)
                    .with_context(|| format!("Arm {} hardware", arm.name.as_str()))?;
                arm_setup(
                    arm,
                    plant,
                    backend.trajectory_tracking,
                    backend.is_powered(),
                    &self.control,
                )
            })
            .collect()
    }
}

fn arm_setup(
    arm: &ConfiguredArm,
    plant: Box<dyn ControllerPlant>,
    tracking: TrajectoryTracking,
    verify_torque: bool,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<(ControllerArm, Link)> {
    let (link, endpoint) = Link::for_controller(&arm.config, Arc::clone(control));
    let mut setup = ArmSetup::new(
        arm.name.as_str().to_owned(),
        arm.config.clone(),
        plant,
        endpoint,
    )
    .with_trajectory_tracking(tracking);
    setup.inspect_startup(verify_torque)?;
    Ok((setup, link))
}

fn simulator_setups(
    arms: &[ConfiguredArm],
    directory: &Path,
    should_stop: impl Fn() -> bool,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<ReadyArms> {
    // INVARIANT: Every arm's plant socket exists before the first accept, so a
    // simulator serving several arms can connect to all of them at once.
    let mut listeners = Vec::new();
    for arm in arms {
        let name = arm.name.as_str();
        let plant_path = directory.join(format!("{name}.plant.sock"));
        let _ = std::fs::remove_file(&plant_path);
        let listener = UnixListener::bind(&plant_path)
            .with_context(|| format!("Cannot listen on {}", plant_path.display()))?;
        listeners.push((arm, listener));
    }
    let mut setups = Vec::new();
    for (arm, listener) in listeners {
        let name = arm.name.as_str();
        let config = &arm.config;
        let timeouts = config
            .simulator_timeouts()
            .context("An arm on a simulator needs a sim_plant section")?;
        tracing::info!(arm = name, "Waiting for the simulator to connect");
        let plant = SocketPlant::accept(
            &listener,
            &config.driven_joints,
            config.joint_count,
            timeouts,
            &should_stop,
        )
        .with_context(|| format!("Arm {name}'s simulator"))?;
        setups.push(arm_setup(
            arm,
            Box::new(plant),
            TrajectoryTracking::Unadjusted,
            false,
            control,
        )?);
    }
    Ok(setups)
}

fn no_physics_setups(
    arms: &[ConfiguredArm],
    plant_lag_seconds: f64,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<ReadyArms> {
    let mut setups = Vec::new();
    for arm in arms {
        let config = &arm.config;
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
        setups.push(arm_setup(
            arm,
            Box::new(plant),
            TrajectoryTracking::Unadjusted,
            false,
            control,
        )?);
    }
    Ok(setups)
}
