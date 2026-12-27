use std::any::Any;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, ensure};
use hebbian_contracts::BackendConfig;
use hebbian_rua_controller::hardware::HardwareDriver;
use hebbian_rua_controller::hardware::profile::{
    HardwareProfile, ProfileGroup, ProfileLayout, ResolvedHardware,
};

use super::{Driver, ProfileTables};

// WHY: Profiles can have unrelated settings types. Erase them only after typed TOML decoding.
trait BoundProfile: std::fmt::Debug + Send + Sync + Any {
    fn adapter_serial(&self, group: &str) -> Option<&str>;
    fn validate(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()>;
    fn resolve(&self, group: &ProfileGroup<'_>) -> anyhow::Result<ResolvedHardware<BackendConfig>>;
}

impl<Profile: HardwareProfile> BoundProfile for Profile {
    fn adapter_serial(&self, group: &str) -> Option<&str> {
        HardwareProfile::adapter_serial(self, group)
    }

    fn validate(&self, layout: &ProfileLayout<'_>) -> anyhow::Result<()> {
        Profile::validate_layout(layout)?;
        HardwareProfile::validate(self, layout)
    }

    fn resolve(&self, group: &ProfileGroup<'_>) -> anyhow::Result<ResolvedHardware<BackendConfig>> {
        let resolved = HardwareProfile::resolve(self, group)?;
        Ok(ResolvedHardware {
            settings: BackendConfig {
                name: Profile::Driver::NAME.to_owned(),
                settings: serde_json::to_value(resolved.settings)?,
            },
            calibrated_limits: resolved.calibrated_limits,
        })
    }
}

#[derive(Clone, Debug)]
pub struct HardwareSettings(Arc<dyn BoundProfile>);

impl HardwareSettings {
    pub(crate) fn parse<Profile: HardwareProfile>(section: toml::Value) -> anyhow::Result<Self> {
        let profile: Profile = section.try_into()?;
        Ok(Self(Arc::new(profile)))
    }

    pub(super) fn resolve(
        &self,
        group: &ProfileGroup<'_>,
    ) -> anyhow::Result<ResolvedHardware<BackendConfig>> {
        self.0.resolve(group)
    }
}

impl super::RobotProfile {
    pub fn adapter_serial(
        &self,
        group: &str,
    ) -> anyhow::Result<Option<hebbian_contracts::AdapterSerial>> {
        let Driver::Hardware(profile) = &self.driver else {
            return Ok(None);
        };
        profile
            .0
            .adapter_serial(group)
            .map(|serial| serial.to_owned().try_into())
            .transpose()
            .map_err(anyhow::Error::msg)
    }

    #[must_use]
    pub fn hardware_profile<Profile: HardwareProfile>(&self) -> Option<&Profile> {
        let Driver::Hardware(profile) = &self.driver else {
            return None;
        };
        let settings: &dyn Any = profile.0.as_ref();
        settings.downcast_ref()
    }
}

/// Apply discovered device settings to a fresh profile before validating its layout and mappings.
pub fn load_hardware_profile<Profile: HardwareProfile>(
    directory: &Path,
    name: &str,
    fragments: &[&str],
    configure: impl FnOnce(&mut Profile) -> anyhow::Result<()>,
) -> anyhow::Result<super::RobotProfile> {
    super::load_profile(directory, name, fragments, |driver| {
        let Driver::Hardware(profile) = driver else {
            anyhow::bail!("Profile {name} requires a hardware driver");
        };
        let settings: &mut dyn Any =
            Arc::get_mut(&mut profile.0).context("Shared hardware profile")?;
        configure(settings.downcast_mut().with_context(|| {
            format!(
                "Profile {name} does not use driver {}",
                Profile::Driver::NAME
            )
        })?)
    })
}

impl Driver {
    pub(super) fn parse(name: &str, tables: &mut toml::Table) -> anyhow::Result<Self> {
        match name {
            "simulator" => Ok(Self::Simulator),
            "backend" => {
                let backends = tables
                    .remove("backends")
                    .context("A backend profile requires [backends]")?;
                Ok(Self::Backend(backends.try_into()?))
            }
            _ => {
                let registration =
                    crate::controller_backend::hardware_profile(name).with_context(|| {
                        format!("No hardware profile registered for driver {name:?}")
                    })?;
                let section = tables
                    .remove(name)
                    .filter(toml::Value::is_table)
                    .with_context(|| format!("Driver {name:?} requires a [{name}] section"))?;
                Ok(Self::Hardware(
                    (registration.parse)(section)
                        .with_context(|| format!("Invalid [{name}] settings"))?,
                ))
            }
        }
    }

    pub(super) fn validate(&self, tables: &ProfileTables) -> anyhow::Result<()> {
        let layout = ProfileLayout {
            control_groups: &tables.control_groups,
            joint_names: &tables.joint_names,
            effort_unit: tables.effort.unit,
            has_tool_frame: tables.tool_frame.is_some(),
            has_gripper: tables.gripper.is_some(),
        };
        match self {
            Self::Simulator => Ok(()),
            Self::Hardware(profile) => profile.0.validate(&layout),
            Self::Backend(backends) => {
                ensure!(
                    backends.len() == tables.control_groups.len()
                        && tables
                            .control_groups
                            .iter()
                            .all(|group| backends.contains_key(group)),
                    "[backends] must configure exactly the control groups listed in the profile"
                );
                for backend in backends.values() {
                    if let Some(registration) =
                        crate::controller_backend::hardware_profile(&backend.name)
                    {
                        (registration.validate_layout)(&layout)?;
                    }
                }
                Ok(())
            }
        }
    }
}
