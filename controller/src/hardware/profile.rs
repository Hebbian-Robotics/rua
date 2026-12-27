//! Typed settings for a linked hardware driver, resolved before opening any device.

use serde::{Serialize, de::DeserializeOwned};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::HardwareDriver;
pub use hebbian_contracts::EffortUnit;

pub struct ProfileLayout<'a> {
    pub control_groups: &'a [String],
    pub joint_names: &'a [String],
    pub effort_unit: EffortUnit,
    pub has_tool_frame: bool,
    pub has_gripper: bool,
}

pub struct ProfileGroup<'a> {
    pub name: &'a str,
    pub joint_names: &'a [String],
    pub gripper_force_fraction: Option<f64>,
    /// An explicit calibration snapshot, when supplied. Otherwise use the driver's default.
    pub calibration_root: Option<&'a Path>,
}

pub struct ResolvedHardware<Settings> {
    pub settings: Settings,
    /// Lower and upper radians in joint order, excluding the gripper. None uses the URDF.
    pub calibrated_limits: Option<Vec<(f64, f64)>>,
}

#[derive(Clone, Copy, Debug)]
pub enum DeviceSource<'a> {
    /// Resolve only deferred references. Leave resolved settings unchanged, including
    /// those from an assignment. The guard inherits the bound settings.
    Configured,
    /// Bind downloaded settings to a local device. Honor shutdown if waiting for it.
    Assigned {
        serial: Option<&'a str>,
        shutdown: Option<&'a AtomicBool>,
    },
}

/// Resolve device identity without opening the bus. Report the selected device's serial
/// when assigned by serial. A missing or different serial rejects the assignment.
pub type DeviceBinder<Settings> =
    fn(&mut Settings, DeviceSource<'_>) -> anyhow::Result<Option<String>>;

/// The TOML section named by the driver's `NAME`. Resolution must not open the device.
pub trait HardwareProfile: DeserializeOwned + std::fmt::Debug + Send + Sync + 'static {
    type Driver: HardwareDriver;
    /// The controller receives these serialized settings under the registered driver's name.
    type Settings: Serialize + DeserializeOwned;

    /// Without a binder, only explicitly configured devices are accepted.
    const BIND_DEVICE: Option<DeviceBinder<Self::Settings>> = None;

    /// A stable device identifier known before opening the controller-side bus.
    /// Used for exclusive assignments and checked by `BIND_DEVICE` on remote controllers.
    fn adapter_serial(&self, _group: &str) -> Option<&str> {
        None
    }

    /// Requirements shared with explicit per-group backend configurations.
    fn validate_layout(_layout: &ProfileLayout<'_>) -> anyhow::Result<()> {
        Ok(())
    }

    /// Validate the complete profile before resolving any individual group.
    fn validate(&self, _layout: &ProfileLayout<'_>) -> anyhow::Result<()> {
        Ok(())
    }

    fn resolve(&self, group: &ProfileGroup<'_>)
    -> anyhow::Result<ResolvedHardware<Self::Settings>>;
}
