//! Read-only device discovery and explicit selection for a linked hardware profile.

use std::path::Path;

use anyhow::{Context, ensure};
use hebbian_rua_controller::hardware::profile::HardwareProfile;
use serde::Serialize;

use super::{Backend, registered_backend, registered_backends};
use crate::profile::RobotProfile;

/// Implement this in the integration executable to support `discover`, `config --profile auto` and `serve`.
pub trait HardwareDiscovery {
    type Profile: HardwareProfile;
    /// A snapshot of device identities and registration status safe to print as JSON.
    type Inventory: Serialize;

    /// Enumerate metadata without acquiring hardware or installing calibration.
    fn discover(registry: Option<&Path>) -> anyhow::Result<Self::Inventory>;

    /// Select a unique matching device from this snapshot. Refuse missing or ambiguous
    /// identities. Load the profile and its calibration without opening the device.
    fn select(
        inventory: Self::Inventory,
        device: Option<&str>,
        profile_directory: &Path,
    ) -> anyhow::Result<RobotProfile>;
}

pub(super) struct Discovery {
    inventory: fn(Option<&Path>) -> anyhow::Result<serde_json::Value>,
    select: fn(&SelectionArguments, &Path) -> anyhow::Result<RobotProfile>,
}

impl Backend {
    /// Register a powered driver together with its typed profile and discovery provider.
    #[must_use]
    pub const fn discoverable<Provider: HardwareDiscovery>() -> Self {
        Self::profile_registration::<Provider::Profile>(Some(Discovery {
            inventory: |directory| Ok(serde_json::to_value(Provider::discover(directory)?)?),
            select: |selection, directory| {
                let inventory = Provider::discover(selection.source.registry_directory.as_deref())?;
                let profile = Provider::select(inventory, selection.device.as_deref(), directory)?;
                ensure!(
                    profile.hardware_profile::<Provider::Profile>().is_some(),
                    "Discovered profile {} belongs to a different driver",
                    profile.name
                );
                Ok(profile)
            },
        }))
    }

    fn discovery(&self) -> Option<&Discovery> {
        self.profile()?.discovery.as_ref()
    }
}

pub(crate) fn print_drivers() -> anyhow::Result<()> {
    let drivers = registered_backends()
        .map(|backend| {
            serde_json::json!({
                "name": backend.name,
                "access": backend.access(),
                "profile": backend.profile().is_some(),
                "discovery": backend.discovery().is_some(),
                "assignment": backend.device_binder().is_some(),
            })
        })
        .collect::<Vec<_>>();
    println!("{}", serde_json::to_string_pretty(&drivers)?);
    Ok(())
}

#[derive(clap::Args, Default)]
pub(crate) struct DiscoverySource {
    /// Driver name from `drivers`. Required when several drivers support discovery.
    #[arg(long)]
    driver: Option<String>,
    /// Use this directory instead of the driver's default device registry.
    // CONSTRAINT: The bundled SO-101 registry names this option in its errors.
    #[arg(long, alias = "so101-config-directory")]
    registry_directory: Option<std::path::PathBuf>,
}

impl DiscoverySource {
    fn provider(&self) -> anyhow::Result<&'static Discovery> {
        if let Some(name) = &self.driver {
            return registered_backend(name)
                .with_context(|| format!("Unknown driver {name:?}. Run `drivers` to list drivers"))?
                .discovery()
                .with_context(|| format!("Driver {name:?} does not support discovery"));
        }
        let mut providers = registered_backends().filter_map(Backend::discovery);
        let provider = providers.next().context("No driver supports discovery")?;
        // ROBOT-SAFETY: Never probe several drivers and pick whichever responds first.
        ensure!(
            providers.next().is_none(),
            "Multiple drivers support discovery. Run `drivers` and select one with --driver"
        );
        Ok(provider)
    }

    pub(crate) fn print_inventory(&self) -> anyhow::Result<()> {
        let inventory = (self.provider()?.inventory)(self.registry_directory.as_deref())?;
        println!("{}", serde_json::to_string_pretty(&inventory)?);
        Ok(())
    }
}

#[derive(clap::Args, Default)]
pub(crate) struct SelectionArguments {
    #[command(flatten)]
    source: DiscoverySource,
    /// Select a device by the identity reported by `discover`.
    #[arg(long, alias = "so101-serial")]
    device: Option<String>,
}

impl SelectionArguments {
    pub(crate) fn is_explicit(&self) -> bool {
        self.source.driver.is_some()
            || self.source.registry_directory.is_some()
            || self.device.is_some()
    }

    pub(crate) fn select(&self, directory: &Path) -> anyhow::Result<RobotProfile> {
        ensure!(
            self.device.as_ref().is_none_or(|id| !id.trim().is_empty()),
            "A device identity cannot be empty"
        );
        (self.source.provider()?.select)(self, directory)
    }
}
