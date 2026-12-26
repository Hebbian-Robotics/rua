use std::path::Path;
use std::time::Duration;

use anyhow::{Context, ensure};
use hebbian_contracts::{BackendConfig, EffortUnit, PlantAccess};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::TrajectoryTracking;
use hebbian_rua_controller::guard::GuardOutcome;
use hebbian_rua_controller::plant::{
    NoPhysicsStandIn, ObservationOnlyPlant, ObservationSource, Plant,
};
use hebbian_rua_simulator::{SocketPlant, fixed_feedback};
use hebbian_rua_so101::FEETECH_BACKEND_NAME;
use hebbian_rua_so101::driver::{
    HardwarePlant, hardware_bus_timing, open_hardware_plant, run_hardware_guard,
    validate_hardware_config,
};

use crate::controller_setup::ConfiguredControlGroup;
use crate::timing::bus_timing_json;

mod setup;
pub(crate) use setup::{
    ConfiguredPlant, HardwareBindings, HardwareGroup, PlantOptions, PlantStartup,
    ReadyControlGroups,
};

pub(crate) trait ControllerPlant: Plant {
    fn bus_timing(&self) -> Option<serde_json::Value> {
        None
    }
}

impl ControllerPlant for NoPhysicsStandIn {}
impl ControllerPlant for SocketPlant {}
impl ControllerPlant for ObservationOnlyPlant {}

impl ControllerPlant for HardwarePlant {
    fn bus_timing(&self) -> Option<serde_json::Value> {
        Some(bus_timing_json(hardware_bus_timing(self)))
    }
}

type OpenPlant = fn(&ControllerConfig, &Path) -> anyhow::Result<Box<dyn ControllerPlant>>;
type RunGuard = fn(&ControllerConfig, u32) -> anyhow::Result<GuardOutcome>;

type OpenExternalObserver =
    fn(&ControllerConfig, &str, Duration) -> anyhow::Result<Box<dyn ObservationSource>>;

enum Observer {
    BuiltIn {
        open: fn(&ControllerConfig) -> anyhow::Result<Box<dyn ObservationSource>>,
    },
    Independent {
        configure: fn(&BackendConfig, EffortUnit) -> anyhow::Result<BackendConfig>,
        open: OpenExternalObserver,
    },
}

enum BackendPlant {
    Powered { open: OpenPlant, guard: RunGuard },
    ObservationOnly(Observer),
}

struct Backend {
    name: &'static str,
    validate: fn(&ControllerConfig) -> anyhow::Result<()>,
    trajectory_tracking: TrajectoryTracking,
    plant: BackendPlant,
}

impl Backend {
    fn open(
        &self,
        control_group: &ConfiguredControlGroup,
        read_budget: Duration,
    ) -> anyhow::Result<Box<dyn ControllerPlant>> {
        match &self.plant {
            BackendPlant::Powered { open, .. } => {
                open(&control_group.config, &control_group.config_path)
            }
            BackendPlant::ObservationOnly(observer) => {
                let source = match observer {
                    Observer::BuiltIn { open } => open(&control_group.config)?,
                    Observer::Independent { open, .. } => open(
                        &control_group.config,
                        control_group.name.as_str(),
                        read_budget,
                    )?,
                };
                Ok(Box::new(ObservationOnlyPlant::new(source)))
            }
        }
    }

    fn guard(&self) -> Option<RunGuard> {
        match self.plant {
            BackendPlant::Powered { guard, .. } => Some(guard),
            BackendPlant::ObservationOnly(_) => None,
        }
    }

    fn access(&self) -> PlantAccess {
        match self.plant {
            BackendPlant::Powered { .. } => PlantAccess::Commandable,
            BackendPlant::ObservationOnly(_) => PlantAccess::ObservationOnly,
        }
    }

    fn is_powered(&self) -> bool {
        self.access() == PlantAccess::Commandable
    }

    fn is_independent_observer(&self) -> bool {
        matches!(
            self.plant,
            BackendPlant::ObservationOnly(Observer::Independent { .. })
        )
    }
}

const BACKENDS: &[Backend] = &[
    Backend {
        name: FEETECH_BACKEND_NAME,
        validate: validate_hardware_config,
        trajectory_tracking: TrajectoryTracking::SlowOnLag,
        plant: BackendPlant::Powered {
            open: |config, path| Ok(Box::new(open_hardware_plant(config, path)?)),
            guard: |config, pid| run_hardware_guard(config, pid, std::io::stdin()),
        },
    },
    Backend {
        name: "fixed_feedback",
        validate: fixed_feedback::validate,
        trajectory_tracking: TrajectoryTracking::Unadjusted,
        plant: BackendPlant::ObservationOnly(Observer::BuiltIn {
            open: fixed_feedback::open,
        }),
    },
    Backend {
        name: hebbian_rua_observation::BACKEND_NAME,
        validate: hebbian_rua_observation::validate,
        trajectory_tracking: TrajectoryTracking::Unadjusted,
        plant: BackendPlant::ObservationOnly(Observer::Independent {
            configure: hebbian_rua_observation::profile_backend,
            open: hebbian_rua_observation::open,
        }),
    },
];

fn registered_backend(name: &str) -> Option<&'static Backend> {
    BACKENDS.iter().find(|backend| backend.name == name)
}

pub(crate) fn profile_backend(
    selection: &BackendConfig,
    effort_unit: EffortUnit,
) -> anyhow::Result<BackendConfig> {
    match registered_backend(&selection.name).map(|backend| &backend.plant) {
        Some(BackendPlant::ObservationOnly(Observer::Independent { configure, .. })) => {
            configure(selection, effort_unit)
        }
        Some(
            BackendPlant::Powered { .. } | BackendPlant::ObservationOnly(Observer::BuiltIn { .. }),
        )
        | None => Ok(selection.clone()),
    }
}

fn registered_access(selection: &BackendConfig) -> Option<PlantAccess> {
    registered_backend(&selection.name).map(Backend::access)
}

pub(crate) fn needs_power_settings(selection: &BackendConfig) -> bool {
    // WHY: Preserve the profile's guard configuration for a remote backend
    // unknown to this server. Its controller must validate it before opening.
    registered_access(selection) != Some(PlantAccess::ObservationOnly)
}

pub(crate) fn plant_access(config: &ControllerConfig) -> PlantAccess {
    match &config.backend {
        None => PlantAccess::Commandable,
        // WHY: A remote driver unknown to the server has no verified write capability.
        Some(selection) => registered_access(selection).unwrap_or(PlantAccess::ObservationOnly),
    }
}

fn backend_for(config: &ControllerConfig) -> anyhow::Result<Option<&'static Backend>> {
    let Some(selection) = &config.backend else {
        return Ok(None);
    };
    let name = selection.name.as_str();
    let backend =
        registered_backend(name).with_context(|| format!("Unknown controller backend {name:?}"))?;
    if backend.is_powered() {
        ensure!(
            config.guard.is_some() && config.enable_checks.is_some(),
            "Backend {name:?} requires guard and enable checks"
        );
    }
    (backend.validate)(config).with_context(|| format!("Invalid settings for backend {name:?}"))?;
    Ok(Some(backend))
}

pub(crate) fn validate_backend(config: &ControllerConfig) -> anyhow::Result<()> {
    backend_for(config).map(|_| ())
}

pub(crate) fn run_guard(
    config: &ControllerConfig,
    controller_pid: u32,
) -> anyhow::Result<GuardOutcome> {
    let run_guard = backend_for(config)?
        .and_then(Backend::guard)
        .context("The configured backend has no hardware guard")?;
    run_guard(config, controller_pid)
}
