use anyhow::{Context, Result, bail, ensure};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::TrajectoryTracking;
use hebbian_rua_controller::guard::GuardedControlGroup;
use hebbian_rua_controller::hardware::profile::{HardwareProfile, ProfileGroup, ResolvedHardware};
use hebbian_rua_controller::plant::{Feedback, Plant, PlantWritePermit, RecoveryObservation};
use hebbian_rua_server::{Backend, HardwareDriver, ServerExtensions, run_server_cli};
use serde::{Deserialize, Serialize};

static DRIVERS: &[Backend] = &[Backend::profiled::<TurntableProfile>()];

fn main() -> Result<()> {
    run_server_cli(ServerExtensions {
        backends: DRIVERS,
        ..Default::default()
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TurntableProfile {
    initial_degrees: f64,
    travel_degrees: [f64; 2],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TurntableSettings {
    initial_radians: f64,
}

impl HardwareProfile for TurntableProfile {
    type Driver = SoftwareTurntable;
    type Settings = TurntableSettings;

    fn resolve(&self, _: &ProfileGroup<'_>) -> Result<ResolvedHardware<Self::Settings>> {
        let [lower, upper] = self.travel_degrees.map(f64::to_radians);
        Ok(ResolvedHardware {
            settings: TurntableSettings {
                initial_radians: self.initial_degrees.to_radians(),
            },
            calibrated_limits: Some(vec![(lower, upper)]),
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
    fn from_config(config: &ControllerConfig) -> Result<Self> {
        let backend = config
            .backend
            .as_ref()
            .context("Missing turntable settings")?;
        let settings = Self::deserialize(&backend.settings)?;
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
