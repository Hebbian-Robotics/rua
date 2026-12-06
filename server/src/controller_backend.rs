use std::path::Path;

use anyhow::{Context, ensure};
use hebbian_rua_core::config::ControllerConfig;
use hebbian_rua_core::control_loop::TrajectoryTracking;
use hebbian_rua_core::guard::GuardOutcome;
use hebbian_rua_core::plant::{NoPhysicsStandIn, Plant};
use hebbian_rua_core::sim_plant::SocketPlant;
use hebbian_rua_core::so101::driver::{
    FEETECH_BACKEND_NAME, HardwarePlant, hardware_bus_timing, open_hardware_plant,
    run_hardware_guard, validate_hardware_config,
};

use crate::timing::bus_timing_json;

pub(crate) trait ControllerPlant: Plant {
    fn bus_timing(&self) -> Option<serde_json::Value> {
        None
    }
}

impl ControllerPlant for NoPhysicsStandIn {}
impl ControllerPlant for SocketPlant {}

impl ControllerPlant for HardwarePlant {
    fn bus_timing(&self) -> Option<serde_json::Value> {
        Some(bus_timing_json(hardware_bus_timing(self)))
    }
}

type OpenPlant = fn(&ControllerConfig, &Path) -> anyhow::Result<Box<dyn ControllerPlant>>;
type RunGuard = fn(&ControllerConfig, u32) -> anyhow::Result<GuardOutcome>;

pub(crate) struct Backend {
    name: &'static str,
    validate: fn(&ControllerConfig) -> anyhow::Result<()>,
    pub open: OpenPlant,
    pub trajectory_tracking: TrajectoryTracking,
    // ROBOT-SAFETY: Powered backends must provide an independent guard.
    // Observation-only plants must refuse enable and motion at the plant boundary.
    pub guard: Option<RunGuard>,
}

const BACKENDS: &[Backend] = &[Backend {
    name: FEETECH_BACKEND_NAME,
    validate: validate_hardware_config,
    open: |config, path| Ok(Box::new(open_hardware_plant(config, path)?)),
    trajectory_tracking: TrajectoryTracking::SlowOnLag,
    guard: Some(|config, pid| run_hardware_guard(config, pid, std::io::stdin())),
}];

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
    if backend.guard.is_some() {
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
        .and_then(|backend| backend.guard)
        .context("The configured backend has no hardware guard")?;
    run_guard(config, controller_pid)
}
