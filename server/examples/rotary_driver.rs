use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::TrajectoryTracking;
use hebbian_rua_controller::guard::GuardedControlGroup;
use hebbian_rua_controller::hardware::profile::{
    DeviceBinder, HardwareProfile, ProfileGroup, ResolvedHardware,
};
use hebbian_rua_controller::plant::{Feedback, Plant, PlantWritePermit, RecoveryObservation};
use hebbian_rua_server::profile::{RobotProfile, load_hardware_profile};
use hebbian_rua_server::{
    Backend, HardwareDiscovery, HardwareDriver, ServerExtensions, run_server_cli,
};
use serde::{Deserialize, Serialize};

const DEVICE: &str = "turntable";
static DRIVERS: &[Backend] = &[Backend::discoverable::<TurntableProfile>()];

fn main() -> Result<()> {
    run_server_cli(ServerExtensions {
        backends: DRIVERS,
        ..Default::default()
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TurntableProfile {
    device: Option<String>,
    initial_degrees: f64,
    travel_degrees: [f64; 2],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TurntableSettings {
    device: String,
    initial_radians: f64,
}

impl HardwareProfile for TurntableProfile {
    type Driver = SoftwareTurntable;
    type Settings = TurntableSettings;

    const BIND_DEVICE: Option<DeviceBinder<Self::Settings>> = Some(|settings, _| {
        settings.check_device()?;
        Ok(Some(DEVICE.to_owned()))
    });

    fn adapter_serial(&self, _: &str) -> Option<&str> {
        self.device.as_deref()
    }

    fn resolve(&self, _: &ProfileGroup<'_>) -> Result<ResolvedHardware<Self::Settings>> {
        let [lower, upper] = self.travel_degrees.map(f64::to_radians);
        Ok(ResolvedHardware {
            settings: TurntableSettings {
                device: self.device.clone().context("Select a turntable")?,
                initial_radians: self.initial_degrees.to_radians(),
            },
            calibrated_limits: Some(vec![(lower, upper)]),
        })
    }
}

impl HardwareDiscovery for TurntableProfile {
    type Profile = Self;
    type Inventory = [&'static str; 1];

    fn discover(registry: Option<&Path>) -> Result<Self::Inventory> {
        ensure!(
            registry.is_none(),
            "The software turntable has no device registry"
        );
        Ok([DEVICE])
    }

    fn select(
        [id]: Self::Inventory,
        device: Option<&str>,
        profile_directory: &Path,
    ) -> Result<RobotProfile> {
        ensure!(
            device.is_none_or(|requested| requested == id),
            "Unknown turntable"
        );
        load_hardware_profile::<Self>(profile_directory, "driver", &[], |settings| {
            settings.device = Some(id.to_owned());
            Ok(())
        })
    }
}

// CONSTRAINT: This software device exists only while its owner runs. A physical
// driver must read the actual torque and position when the guard reopens it.
struct SoftwareTurntable {
    angle: f64,
    powered: bool,
}

impl TurntableSettings {
    fn check_device(&self) -> Result<()> {
        ensure!(self.device == DEVICE, "Unknown software device");
        Ok(())
    }

    fn from_config(config: &ControllerConfig) -> Result<Self> {
        let backend = config
            .backend
            .as_ref()
            .context("Missing turntable settings")?;
        let settings = Self::deserialize(&backend.settings)?;
        settings.check_device()?;
        ensure!(
            config.joint_count == 1
                && config.driven_joints == ["rotation"]
                && config.gripper.is_none(),
            "Expected a single rotation joint"
        );
        ensure!(
            (config.lower_limits[0]..=config.upper_limits[0]).contains(&settings.initial_radians),
            "Initial angle outside turntable travel"
        );
        Ok(settings)
    }
}

impl HardwareDriver for SoftwareTurntable {
    const NAME: &'static str = "software_turntable";
    const TRACKING: TrajectoryTracking = TrajectoryTracking::Unadjusted;

    fn validate(config: &ControllerConfig) -> Result<()> {
        TurntableSettings::from_config(config).map(drop)
    }

    fn open(config: &ControllerConfig) -> Result<Self> {
        Ok(Self {
            angle: TurntableSettings::from_config(config)?.initial_radians,
            powered: false,
        })
    }

    fn inspect(config: &ControllerConfig) -> Result<()> {
        println!("Rotation in radians: {}", Self::open(config)?.angle);
        Ok(())
    }

    fn disable(config: &ControllerConfig) -> Result<()> {
        GuardedControlGroup::release(&mut Self::open(config)?)
    }
}

impl Plant for SoftwareTurntable {
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> Result<()> {
        feedback.clear();
        feedback.positions.push(self.angle);
        feedback.velocities.push(0.0);
        feedback.efforts.push(0.0);
        Ok(())
    }

    fn observe_recovery(&mut self) -> Result<RecoveryObservation> {
        Ok(RecoveryObservation {
            feedback: self.read_feedback()?,
            motor_torque: vec![(1, self.powered)],
            health_issue: None,
        })
    }

    fn command(&mut self, _: &PlantWritePermit, positions: &[f64], _: f64) -> Result<()> {
        ensure!(self.powered, "Turntable is disabled");
        let [angle] = positions else {
            bail!("Expected one rotation target")
        };
        self.angle = *angle;
        Ok(())
    }

    fn command_gripper(&mut self, _: &PlantWritePermit, _: f64) -> Result<()> {
        bail!("The turntable has no gripper")
    }

    fn preflight(&mut self) -> Result<()> {
        Ok(())
    }

    fn enable(&mut self, _: &PlantWritePermit) -> Result<()> {
        self.powered = true;
        Ok(())
    }

    fn release(&mut self, _: &PlantWritePermit) -> Result<()> {
        GuardedControlGroup::release(self)
    }
}

impl GuardedControlGroup for SoftwareTurntable {
    fn read(&mut self) -> Result<(Feedback, Vec<bool>)> {
        Ok((self.read_feedback()?, vec![self.powered]))
    }

    fn release(&mut self) -> Result<()> {
        self.powered = false;
        Ok(())
    }
}
