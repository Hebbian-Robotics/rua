//! Compile a trusted hardware driver into the server, controller and guard.

use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::TrajectoryTracking;
use hebbian_rua_controller::guard::{self, GuardedControlGroup, GuardedPlant};
use hebbian_rua_controller::plant::Plant;

use super::{Backend, BackendPlant, ControllerPlant, Hardware};

/// One powered rotary group. The controller and the independent guard open
/// the same device in separate processes using the same validated settings.
pub trait HardwareDriver: Plant + GuardedControlGroup + Sized + 'static {
    const NAME: &'static str;
    const TRACKING: TrajectoryTracking;

    /// Reject unsupported configurations without opening a device.
    fn validate(config: &ControllerConfig) -> anyhow::Result<()>;
    /// Acquire exclusive access without changing torque or motion targets.
    fn open(config: &ControllerConfig) -> anyhow::Result<Self>;
    /// Report read-only diagnostics for the check-control-group command.
    fn inspect(config: &ControllerConfig) -> anyhow::Result<()>;
    /// Disable torque without starting a controller.
    fn disable(config: &ControllerConfig) -> anyhow::Result<()>;

    fn bus_timing(&self) -> Option<serde_json::Value> {
        None
    }
}

impl<Driver: HardwareDriver> ControllerPlant for GuardedPlant<Driver> {
    fn bus_timing(&self) -> Option<serde_json::Value> {
        self.inner().bus_timing()
    }
}

impl Backend {
    /// Register a hardware driver with RUA's guard and startup checks.
    #[must_use]
    pub const fn powered<Driver: HardwareDriver>() -> Self {
        Self {
            name: Driver::NAME,
            validate: Driver::validate,
            trajectory_tracking: Driver::TRACKING,
            plant: BackendPlant::Powered(Hardware {
                open: |config, path| {
                    Ok(Box::new(GuardedPlant::new(
                        Driver::open(config)?,
                        Some(path),
                    )))
                },
                guard: |config, pid| {
                    guard::guard(config, pid, std::io::stdin(), || Driver::open(config))
                },
                inspect: Driver::inspect,
                disable: Driver::disable,
            }),
        }
    }
}
