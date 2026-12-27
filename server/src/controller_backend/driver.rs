use hebbian_rua_controller::guard::{self, GuardedPlant};
use hebbian_rua_controller::hardware::HardwareDriver;
use hebbian_rua_controller::hardware::profile::HardwareProfile;

use super::{Backend, BackendPlant, ControllerPlant, Hardware, ProfileRegistration};

impl<Driver: HardwareDriver> ControllerPlant for GuardedPlant<Driver> {
    fn bus_timing(&self) -> Option<serde_json::Value> {
        self.inner().bus_timing()
    }
}

impl Backend {
    /// Register a hardware driver with RUA's guard and startup checks.
    #[must_use]
    pub const fn powered<Driver: HardwareDriver>() -> Self {
        Self::hardware_driver::<Driver>(None)
    }

    /// Register a powered driver with a typed profile section and per-group resolution.
    #[must_use]
    pub const fn profiled<Profile: HardwareProfile>() -> Self {
        Self::hardware_driver::<Profile::Driver>(Some(ProfileRegistration {
            parse: crate::profile::HardwareSettings::parse::<Profile>,
            validate_layout: Profile::validate_layout,
        }))
    }

    const fn hardware_driver<Driver: HardwareDriver>(profile: Option<ProfileRegistration>) -> Self {
        Self {
            name: Driver::NAME,
            validate: Driver::validate,
            trajectory_tracking: Driver::TRACKING,
            plant: BackendPlant::Powered(Hardware {
                profile,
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
