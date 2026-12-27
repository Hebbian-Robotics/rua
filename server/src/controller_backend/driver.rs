use anyhow::{Context, ensure};
use hebbian_rua_controller::config::ControllerConfigInput;
use hebbian_rua_controller::guard::{self, GuardedPlant};
use hebbian_rua_controller::hardware::HardwareDriver;
use hebbian_rua_controller::hardware::profile::{DeviceSource, HardwareProfile};
use serde::Deserialize;

use super::{
    Backend, BackendPlant, ControllerPlant, Hardware, ProfileRegistration, registered_backend,
    required_backend,
};

pub(super) type BindDevice = fn(&mut ControllerConfigInput, DeviceSource<'_>) -> anyhow::Result<()>;

fn without_hardware(_: &mut ControllerConfigInput, source: DeviceSource<'_>) -> anyhow::Result<()> {
    if let DeviceSource::Assigned { serial, .. } = source {
        ensure!(
            serial.is_none(),
            "An assigned adapter requires a hardware backend"
        );
    }
    Ok(())
}

fn bind_profile<Profile: HardwareProfile>(
    input: &mut ControllerConfigInput,
    source: DeviceSource<'_>,
) -> anyhow::Result<()> {
    let bind = Profile::BIND_DEVICE.context("Missing device binder")?;
    let backend = input.backend.as_mut().context("Missing hardware backend")?;
    let mut settings = Profile::Settings::deserialize(&backend.settings)?;
    let selected = bind(&mut settings, source)?;
    if let DeviceSource::Assigned {
        serial: Some(expected),
        ..
    } = source
    {
        ensure!(
            selected.as_deref() == Some(expected),
            "Driver did not bind the assigned adapter {expected:?}"
        );
    }
    backend.settings = serde_json::to_value(settings)?;
    Ok(())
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
        Self::hardware_driver::<Driver>(None, None)
    }

    /// Register a powered driver with a typed profile section and per-group resolution.
    #[must_use]
    pub const fn profiled<Profile: HardwareProfile>() -> Self {
        Self::profile_registration::<Profile>(None)
    }

    pub(super) const fn profile_registration<Profile: HardwareProfile>(
        discovery: Option<super::discovery::Discovery>,
    ) -> Self {
        Self::hardware_driver::<Profile::Driver>(
            Some(ProfileRegistration {
                parse: crate::profile::HardwareSettings::parse::<Profile>,
                validate_layout: Profile::validate_layout,
                discovery,
            }),
            if Profile::BIND_DEVICE.is_some() {
                Some(bind_profile::<Profile>)
            } else {
                None
            },
        )
    }

    pub(super) const fn with_binding(mut self, bind_device: BindDevice) -> Self {
        if let BackendPlant::Powered(hardware) = &mut self.plant {
            hardware.bind_device = Some(bind_device);
        }
        self
    }

    pub(super) fn device_binder(&self) -> Option<BindDevice> {
        match &self.plant {
            BackendPlant::Powered(hardware) => hardware.bind_device,
            // WHY: The controller chooses the observation socket locally.
            BackendPlant::ObservationOnly { .. } => Some(without_hardware),
        }
    }

    pub(crate) fn bind_device(
        input: &mut ControllerConfigInput,
        source: DeviceSource<'_>,
    ) -> anyhow::Result<()> {
        let Some(selection) = &input.backend else {
            return without_hardware(input, source);
        };
        let bind = match source {
            // WHY: Stand-ins and simulators can use configs for unlinked hardware.
            // A physical controller requires the backend when it prepares its plant.
            DeviceSource::Configured => {
                let Some(bind) = registered_backend(&selection.name).and_then(Self::device_binder)
                else {
                    return Ok(());
                };
                bind
            }
            DeviceSource::Assigned { .. } => required_backend(&selection.name)?
                .device_binder()
                .with_context(|| {
                    format!(
                        "Driver {:?} does not support automatic assignment. Supply --control-group",
                        selection.name
                    )
                })?,
        };
        bind(input, source)
    }

    const fn hardware_driver<Driver: HardwareDriver>(
        profile: Option<ProfileRegistration>,
        bind_device: Option<BindDevice>,
    ) -> Self {
        Self {
            name: Driver::NAME,
            validate: |config| {
                if let Some(space) = &config.command_space {
                    ensure!(
                        Driver::supports_command_space(space),
                        "Hardware driver {} does not support the requested command_space",
                        Driver::NAME
                    );
                }
                Driver::validate(config)
            },
            trajectory_tracking: Driver::TRACKING,
            plant: BackendPlant::Powered(Hardware {
                profile,
                bind_device,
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
