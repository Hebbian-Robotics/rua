use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use crate::profile::{HardwareSettings, discovery::So101Profile};
use anyhow::{Context, ensure};
use hebbian_contracts::{BackendConfig, EffortUnit, PlantAccess};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_loop::TrajectoryTracking;
use hebbian_rua_controller::guard::GuardOutcome;
use hebbian_rua_controller::hardware::profile::ProfileLayout;
use hebbian_rua_controller::plant::{
    NoPhysicsStandIn, ObservationOnlyPlant, ObservationSource, Plant,
};
use hebbian_rua_simulator::SocketPlant;

use crate::controller_setup::ConfiguredControlGroup;

pub(crate) mod discovery;
mod driver;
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

type OpenPlant = fn(&ControllerConfig, &Path) -> anyhow::Result<Box<dyn ControllerPlant>>;
type RunGuard = fn(&ControllerConfig, u32) -> anyhow::Result<GuardOutcome>;

type OpenExternalObserver =
    fn(&ControllerConfig, &str, Duration) -> anyhow::Result<Box<dyn ObservationSource>>;

pub(crate) struct ProfileRegistration {
    discovery: Option<discovery::Discovery>,
    pub parse: fn(toml::Value) -> anyhow::Result<HardwareSettings>,
    pub validate_layout: fn(&ProfileLayout<'_>) -> anyhow::Result<()>,
}

pub(crate) struct Hardware {
    bind_device: Option<driver::BindDevice>,
    profile: Option<ProfileRegistration>,
    open: OpenPlant,
    pub guard: RunGuard,
    pub inspect: fn(&ControllerConfig) -> anyhow::Result<()>,
    pub disable: fn(&ControllerConfig) -> anyhow::Result<()>,
}

enum BackendPlant {
    Powered(Hardware),
    ObservationOnly {
        configure: fn(&BackendConfig, EffortUnit) -> anyhow::Result<BackendConfig>,
        open: OpenExternalObserver,
    },
}

pub struct Backend {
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
            BackendPlant::Powered(Hardware { open, .. }) => {
                open(&control_group.config, &control_group.config_path)
            }
            BackendPlant::ObservationOnly { open, .. } => {
                let source = open(
                    &control_group.config,
                    control_group.name.as_str(),
                    read_budget,
                )?;
                Ok(Box::new(ObservationOnlyPlant::new(source)))
            }
        }
    }

    fn access(&self) -> PlantAccess {
        match self.plant {
            BackendPlant::Powered(_) => PlantAccess::Commandable,
            BackendPlant::ObservationOnly { .. } => PlantAccess::ObservationOnly,
        }
    }

    fn profile(&self) -> Option<&ProfileRegistration> {
        match &self.plant {
            BackendPlant::Powered(hardware) => hardware.profile.as_ref(),
            BackendPlant::ObservationOnly { .. } => None,
        }
    }

    fn is_powered(&self) -> bool {
        self.access() == PlantAccess::Commandable
    }
}

const BACKENDS: &[Backend] = &[
    Backend::discoverable::<So101Profile>().with_binding(So101Profile::bind_device),
    Backend {
        name: hebbian_rua_observation::BACKEND_NAME,
        validate: hebbian_rua_observation::validate,
        trajectory_tracking: TrajectoryTracking::Unadjusted,
        plant: BackendPlant::ObservationOnly {
            configure: hebbian_rua_observation::profile_backend,
            open: hebbian_rua_observation::open,
        },
    },
];

// INVARIANT: Install the same immutable registry before dispatch in every
// process, including re-executed controller and guard children.
static EXTENSIONS: OnceLock<&'static [Backend]> = OnceLock::new();

pub(crate) fn install(backends: &'static [Backend]) -> anyhow::Result<()> {
    let mut names = std::collections::HashSet::new();
    for backend in BACKENDS.iter().chain(backends) {
        ensure!(
            !backend.name.is_empty() && backend.name.trim() == backend.name,
            "Invalid backend name {:?}",
            backend.name
        );
        if backend.profile().is_some() {
            ensure!(
                !matches!(backend.name, "simulator" | "backend" | "backends"),
                "Reserved hardware profile name {:?}",
                backend.name
            );
        }
        ensure!(
            names.insert(backend.name),
            "Duplicate backend name {:?}",
            backend.name
        );
    }
    EXTENSIONS
        .set(backends)
        .map_err(|_| anyhow::anyhow!("Backends already installed"))
}

fn registered_backends() -> impl Iterator<Item = &'static Backend> {
    BACKENDS
        .iter()
        .chain(EXTENSIONS.get().copied().unwrap_or_default())
}

fn registered_backend(name: &str) -> Option<&'static Backend> {
    registered_backends().find(|backend| backend.name == name)
}

pub(crate) fn hardware_profile(name: &str) -> Option<&'static ProfileRegistration> {
    registered_backend(name)?.profile()
}

fn required_backend(name: &str) -> anyhow::Result<&'static Backend> {
    registered_backend(name).with_context(|| format!("Unknown controller backend {name:?}"))
}

pub(crate) fn profile_backend(
    selection: &BackendConfig,
    effort_unit: EffortUnit,
) -> anyhow::Result<BackendConfig> {
    match registered_backend(&selection.name).map(|backend| &backend.plant) {
        Some(BackendPlant::ObservationOnly { configure, .. }) => configure(selection, effort_unit),
        Some(BackendPlant::Powered(_)) | None => Ok(selection.clone()),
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
    let backend = required_backend(name)?;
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

pub(crate) fn hardware(config: &ControllerConfig) -> anyhow::Result<&'static Hardware> {
    match backend_for(config)?.map(|backend| &backend.plant) {
        Some(BackendPlant::Powered(hardware)) => Ok(hardware),
        _ => anyhow::bail!("The configured backend has no powered hardware"),
    }
}
