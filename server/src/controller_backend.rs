use std::path::Path;

use anyhow::{Context, ensure};
use hebbian_rua_core::config::ControllerConfig;
use hebbian_rua_core::control_loop::TrajectoryTracking;
use hebbian_rua_core::guard::GuardOutcome;
use hebbian_rua_core::plant::{NoPhysicsStandIn, ObservationOnlyPlant, ObservationSource, Plant};
use hebbian_rua_simulator::{SocketPlant, fixed_feedback};
use hebbian_rua_so101::FEETECH_BACKEND_NAME;
use hebbian_rua_so101::driver::{
    HardwarePlant, hardware_bus_timing, open_hardware_plant, run_hardware_guard,
    validate_hardware_config,
};

use crate::timing::bus_timing_json;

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

pub(crate) struct Backend {
    name: &'static str,
    validate: fn(&ControllerConfig) -> anyhow::Result<()>,
    pub trajectory_tracking: TrajectoryTracking,
    plant: BackendPlant,
}

impl Backend {
    pub(crate) fn open(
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

    pub(crate) fn is_powered(&self) -> bool {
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

pub(crate) fn backend_for(config: &ControllerConfig) -> anyhow::Result<Option<&'static Backend>> {
    let Some(name) = config
        .backend
        .as_ref()
        .map(|backend| backend.name.as_str())
        .or_else(|| config.feetech.as_ref().map(|_| FEETECH_BACKEND_NAME))
    else {
        return Ok(None);
    };
    let backend = BACKENDS
        .iter()
        .find(|backend| backend.name == name)
        .with_context(|| format!("Unknown controller backend {name:?}"))?;
    if backend.is_powered() {
        ensure!(
            config.guard.is_some() && config.enable_checks.is_some(),
            "Backend {name:?} requires guard and enable checks"
        );
    }
    (backend.validate)(config).with_context(|| format!("Invalid settings for backend {name:?}"))?;
    Ok(Some(backend))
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
