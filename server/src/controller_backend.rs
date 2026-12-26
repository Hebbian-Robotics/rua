use std::path::Path;

use anyhow::{Context, ensure};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_link::PlantAccess;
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

use crate::timing::bus_timing_json;

mod setup;
pub(crate) use setup::{
    ControllerControlGroup, HardwareGroup, PlantOptions, PlantStartup, ReadyControlGroups,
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

type OpenObservationSource = fn(&ControllerConfig) -> anyhow::Result<Box<dyn ObservationSource>>;

enum BackendPlant {
    Powered { open: OpenPlant, guard: RunGuard },
    ObservationOnly { open: OpenObservationSource },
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
        config: &ControllerConfig,
        path: &Path,
    ) -> anyhow::Result<Box<dyn ControllerPlant>> {
        match self.plant {
            BackendPlant::Powered { open, .. } => open(config, path),
            BackendPlant::ObservationOnly { open } => {
                Ok(Box::new(ObservationOnlyPlant::new(open(config)?)))
            }
        }
    }

    fn guard(&self) -> Option<RunGuard> {
        match self.plant {
            BackendPlant::Powered { guard, .. } => Some(guard),
            BackendPlant::ObservationOnly { .. } => None,
        }
    }

    fn is_powered(&self) -> bool {
        matches!(self.plant, BackendPlant::Powered { .. })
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
        plant: BackendPlant::ObservationOnly {
            open: fixed_feedback::open,
        },
    },
];

fn registered_backend(name: &str) -> Option<&'static Backend> {
    BACKENDS.iter().find(|backend| backend.name == name)
}

pub(crate) fn plant_access(config: &ControllerConfig) -> PlantAccess {
    match &config.backend {
        None => PlantAccess::Commandable,
        Some(selection) if registered_backend(&selection.name).is_some_and(Backend::is_powered) => {
            PlantAccess::Commandable
        }
        // WHY: A remote driver unknown to the server has no verified write capability.
        Some(_) => PlantAccess::ObservationOnly,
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
