use anyhow::{Result, bail, ensure};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::TrajectoryTracking;
use hebbian_rua_controller::guard::GuardedControlGroup;
use hebbian_rua_controller::plant::{Feedback, Plant, PlantWritePermit, RecoveryObservation};
use hebbian_rua_server::{Backend, HardwareDriver, ServerExtensions, run_server_cli};

static DRIVERS: &[Backend] = &[Backend::powered::<SoftwareTurntable>()];

fn main() -> Result<()> {
    run_server_cli(ServerExtensions {
        backends: DRIVERS,
        ..Default::default()
    })
}

// CONSTRAINT: This software device exists only while its owner runs. A physical
// driver must read the actual torque and position when the guard reopens it.
#[derive(Default)]
struct SoftwareTurntable {
    angle: f64,
    powered: bool,
}

impl HardwareDriver for SoftwareTurntable {
    const NAME: &'static str = "software_turntable";
    const TRACKING: TrajectoryTracking = TrajectoryTracking::Unadjusted;

    fn validate(config: &ControllerConfig) -> Result<()> {
        ensure!(
            config.driven_joints == ["rotation"] && config.gripper.is_none(),
            "Expected a single rotation joint"
        );
        Ok(())
    }

    fn open(_: &ControllerConfig) -> Result<Self> {
        Ok(Self::default())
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
