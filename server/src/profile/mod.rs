mod controller_config;
pub mod discovery;
mod robot_assembly;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use hebbian_contracts::{BasePose, ControllerKind, EffortUnit, JawClosingAxis, PolicyKind};
use serde::Deserialize;

use hebbian_rua_so101::settings::FeetechSettings;

pub use controller_config::{
    JointLimitSource, controller_config, controller_config_input, urdf_joint_limits,
};
pub use hebbian_contracts::{EnableChecks, GuardConfig as GuardTiming};

// CONSTRAINT: A descriptive per-joint reference; it never commands motion or proves support.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestReference {
    pub joint_positions_radians: Vec<f64>,
    pub joint_tolerances_radians: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlTiming {
    pub frequency_hertz: f64,
    pub loop_deadline_seconds: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackingLimits {
    pub following_lag_seconds: f64,
    pub static_margin_radians: f64,
    pub settled_error_radians: f64,
    pub settle_dwell_seconds: f64,
    pub settle_timeout_seconds: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrajectoryLimits {
    pub acceleration_limit: f64,
    pub jerk_limit: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionRequestLimits {
    pub default_joint_speed: f64,
    pub max_joint_speed: f64,
}

#[derive(Debug, Clone)]
struct HardwarePowerSettings {
    enable: EnableChecks,
    guard: GuardTiming,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffortLimits {
    pub unit: EffortUnit,
    pub joint_effort_limits: Vec<f64>,
    #[serde(default)]
    pub reported_load_percent_per_radian_of_lead: Option<Vec<f64>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GripperSettings {
    pub closed_position_radians: f64,
    pub open_position_radians: f64,
    pub force_fraction: f64,
    pub position_tolerance_radians: f64,
    pub contact_dwell_seconds: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UrdfNaming {
    GroupPrefixed,
    Plain,
}

fn default_policy_max_joint_speed() -> f64 {
    2.5
}

fn default_policy_position_tolerance() -> f64 {
    0.02
}

fn default_policy_orientation_tolerance() -> f64 {
    0.1
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySettings {
    pub kind: PolicyKind,
    pub reach_deadline_seconds: f64,
    pub settle_dwell_seconds: f64,
    pub settled_velocity_radians_per_second: f64,
    pub preview_lag_seconds: f64,
    // CONSTRAINT: A free joint passes the settle speed within 0.1 s of a full policy lead at
    // the measured 4-cycle servo delay; a target held there longer means a blocked joint.
    pub stall_seconds: f64,
    #[serde(default)]
    pub onnx: Option<PathBuf>,
    #[serde(default = "default_policy_max_joint_speed")]
    pub max_joint_speed: f64,
    #[serde(default = "default_policy_position_tolerance")]
    pub position_tolerance_meters: f64,
    #[serde(default = "default_policy_orientation_tolerance")]
    pub orientation_tolerance_radians: f64,
}

fn enabled() -> bool {
    true
}

fn default_surface_leeway() -> f64 {
    0.01
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceGuardSettings {
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub surface_height_meters: f64,
    #[serde(default = "default_surface_leeway")]
    pub leeway_meters: f64,
}

impl Default for SurfaceGuardSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            surface_height_meters: 0.0,
            leeway_meters: default_surface_leeway(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    Feetech,
    Simulator,
    Backend,
}

#[derive(Debug, Clone)]
pub enum Driver {
    Feetech(Box<FeetechSettings>),
    Simulator,
    Backend(BTreeMap<String, hebbian_contracts::BackendConfig>),
}

fn default_self_collision_tolerance() -> f64 {
    0.01
}

fn group_prefixed() -> UrdfNaming {
    UrdfNaming::GroupPrefixed
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileTables {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    joint_limit_recovery_tolerance_radians: f64,
    #[serde(default)]
    self_collision_check: bool,
    #[serde(default = "default_self_collision_tolerance")]
    self_collision_penetration_tolerance_meters: f64,
    #[serde(default)]
    allowed_collision_pairs: Vec<[String; 2]>,
    controller: Option<ControllerKind>,
    #[serde(default)]
    policy: Option<PolicySettings>,
    driver: DriverKind,
    #[serde(default)]
    backends: BTreeMap<String, hebbian_contracts::BackendConfig>,
    control_groups: Vec<String>,
    urdf: PathBuf,
    #[serde(default = "group_prefixed")]
    urdf_naming: UrdfNaming,
    #[serde(default)]
    cameras: BTreeMap<String, String>,
    #[serde(default)]
    base_poses: BTreeMap<String, BasePose>,
    joint_names: Vec<String>,
    #[serde(default)]
    rest_reference: Option<RestReference>,
    tool_frame: Option<String>,
    #[serde(default)]
    jaw_yaw_roll_joint: Option<String>,
    jaw_closing_axis: Option<JawClosingAxis>,
    control: ControlTiming,
    tracking: TrackingLimits,
    trajectory: TrajectoryLimits,
    motion: MotionRequestLimits,
    enable: Option<EnableChecks>,
    guard: Option<GuardTiming>,
    effort: EffortLimits,
    #[serde(default)]
    surface_guard: SurfaceGuardSettings,
    #[serde(default)]
    gripper: Option<GripperSettings>,
    #[serde(default)]
    feetech: Option<FeetechSettings>,
}

#[derive(Debug, Clone)]
pub struct ToolFrame {
    pub link: String,
    pub jaw_closing_axis: JawClosingAxis,
    pub jaw_yaw_roll_joint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RobotProfile {
    pub name: String,
    pub description: String,
    pub joint_limit_recovery_tolerance_radians: f64,
    pub self_collision_penetration_tolerance_meters: Option<f64>,
    pub allowed_collision_pairs: Vec<[String; 2]>,
    pub policy: Option<PolicySettings>,
    pub driver: Driver,
    pub control_groups: Vec<String>,
    pub urdf: PathBuf,
    pub urdf_naming: UrdfNaming,
    pub cameras: BTreeMap<String, String>,
    pub usb_cameras: BTreeMap<String, String>,
    pub base_poses: BTreeMap<String, BasePose>,
    pub joint_names: Vec<String>,
    pub rest_reference: Option<RestReference>,
    pub tool_frame: Option<ToolFrame>,
    pub control: ControlTiming,
    pub tracking: TrackingLimits,
    pub trajectory: TrajectoryLimits,
    pub motion: MotionRequestLimits,
    power_settings: Option<HardwarePowerSettings>,
    pub effort: EffortLimits,
    pub surface_guard: SurfaceGuardSettings,
    pub gripper: Option<GripperSettings>,
}

impl RobotProfile {
    #[must_use]
    pub fn joint_count(&self) -> usize {
        self.joint_names.len()
    }

    #[must_use]
    pub fn urdf_name(&self, control_group: &str, name: &str) -> String {
        match self.urdf_naming {
            UrdfNaming::GroupPrefixed => format!("{control_group}_{name}"),
            UrdfNaming::Plain => name.to_owned(),
        }
    }

    #[must_use]
    pub fn motion_joint_names(&self, control_group: &str) -> Vec<String> {
        self.joint_names
            .iter()
            .map(|joint| self.urdf_name(control_group, joint))
            .collect()
    }

    #[must_use]
    pub fn tool_frame_for_group(&self, control_group: &str) -> Option<String> {
        self.tool_frame
            .as_ref()
            .map(|tool| self.urdf_name(control_group, &tool.link))
    }

    #[must_use]
    pub fn feetech(&self) -> Option<&FeetechSettings> {
        match &self.driver {
            Driver::Feetech(settings) => Some(settings),
            Driver::Simulator | Driver::Backend(_) => None,
        }
    }
}

pub fn default_profile_directory() -> anyhow::Result<PathBuf> {
    if let Some(directory) =
        std::env::var_os(PROFILE_DIRECTORY_VARIABLE).filter(|value| !value.is_empty())
    {
        return Ok(PathBuf::from(directory));
    }
    if let Some(directory) = std::env::var_os("HEBBIAN_RUA_INSTALL_DATA")
        .map(|directory| PathBuf::from(directory).join("share/hebbian-rua/robots"))
        .filter(|directory| directory.is_dir())
    {
        return Ok(directory);
    }
    // WHY: A build in target/<profile>/ and an installed copy beside a checkout both
    // find it above the binary; a run from a checkout finds it above the cwd.
    let mut starts = Vec::new();
    if let Ok(binary) = std::env::current_exe().and_then(std::fs::canonicalize) {
        starts.push(binary);
    }
    if let Ok(working_directory) = std::env::current_dir() {
        starts.push(working_directory);
    }
    starts
        .iter()
        .flat_map(|start| start.ancestors())
        .flat_map(|ancestor| {
            [
                ancestor.join("share/hebbian-rua/robots"),
                ancestor.join("data/share/hebbian-rua/robots"),
                ancestor.join("robots"),
            ]
        })
        .find(|candidate| candidate.is_dir())
        .with_context(|| {
            format!(
                "No robots/ directory above the server binary or the working directory; \
                 set {PROFILE_DIRECTORY_VARIABLE} or pass --profile-directory"
            )
        })
}

pub const PROFILE_DIRECTORY_VARIABLE: &str = "HEBBIAN_PROFILE_DIRECTORY";

// CONSTRAINT: Override's values win; a table in both keeps the base's other keys. Only
// top-level tables merge: a value inside one, such as the per-group ports, is
// replaced whole, so an extending profile can drop the base's control groups.
fn merge_tables(base: &mut toml::Table, overrides: toml::Table) -> anyhow::Result<()> {
    for (key, value) in overrides {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(section)) => {
                // INVARIANT: Effort limits and load calibration are specific to
                // the base profile's unit and cannot be reinterpreted in another.
                if key == "effort"
                    && let (Some(previous), Some(next)) =
                        (existing.get("unit"), section.get("unit"))
                    && previous != next
                {
                    ensure!(
                        section.contains_key("joint_effort_limits"),
                        "Changing [effort] unit from {previous} to {next} requires joint_effort_limits in the new unit"
                    );
                    existing.remove("reported_load_percent_per_radian_of_lead");
                }
                existing.extend(section);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
    Ok(())
}

fn resolve_local_asset(table: &mut toml::Table, key: &str, directory: &Path) {
    if let Some(toml::Value::String(value)) = table.get_mut(key) {
        let path = Path::new(value);
        if path.is_relative() {
            *value = directory.join(path).to_string_lossy().into_owned();
        }
    }
}

fn named_profile_path(directory: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let filename = format!("{name}.toml");
    let explicit_directory_profile = directory.join(&filename);
    if explicit_directory_profile.is_file() {
        return Ok(explicit_directory_profile);
    }
    let mut matching_profile = None;
    for model in std::fs::read_dir(directory)
        .with_context(|| format!("Cannot read profile directory {}", directory.display()))?
    {
        let candidate = model?.path().join("profiles").join(&filename);
        if candidate.is_file() {
            ensure!(
                matching_profile.is_none(),
                "Profile {name} is defined under more than one robot model in {}",
                directory.display()
            );
            matching_profile = Some(candidate);
        }
    }
    matching_profile
        .with_context(|| format!("Cannot find profile {name} in {}", directory.display()))
}

fn profile_tables(directory: &Path, name: &str, depth: usize) -> anyhow::Result<toml::Table> {
    ensure!(
        depth < 16,
        "Profile {name} exceeds the inheritance limit of 16 profiles"
    );
    let requested_path = Path::new(name);
    let path = if requested_path.is_absolute() {
        requested_path.to_owned()
    } else {
        named_profile_path(directory, name)?
    };
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("Cannot read the profile {}", path.display()))?;
    let mut tables: toml::Table =
        toml::from_str(&text).with_context(|| format!("Cannot parse {}", path.display()))?;
    if requested_path.is_absolute() || path.parent() != Some(directory) {
        let local_directory = path
            .parent()
            .context("Profile file has no parent directory")?;
        resolve_local_asset(&mut tables, "urdf", local_directory);
        if let Some(toml::Value::Table(policy)) = tables.get_mut("policy") {
            resolve_local_asset(policy, "onnx", local_directory);
        }
        if let Some(toml::Value::Table(model)) = tables.get_mut("robot_assembly") {
            resolve_local_asset(model, "manifest", local_directory);
        }
    }
    let bases = match tables.remove("extends") {
        None => Vec::new(),
        Some(toml::Value::String(base)) => vec![base],
        Some(toml::Value::Array(bases)) => bases
            .into_iter()
            .map(|base| match base {
                toml::Value::String(base) => Ok(base),
                other @ (toml::Value::Integer(_)
                | toml::Value::Float(_)
                | toml::Value::Boolean(_)
                | toml::Value::Datetime(_)
                | toml::Value::Array(_)
                | toml::Value::Table(_)) => {
                    bail!("{}: extends names a non-string {other}", path.display())
                }
            })
            .collect::<anyhow::Result<_>>()?,
        Some(other) => bail!(
            "{}: extends must be a name or a list, not {other}",
            path.display()
        ),
    };
    let mut merged = toml::Table::new();
    for base in bases {
        merge_tables(&mut merged, profile_tables(directory, &base, depth + 1)?)?;
    }
    merge_tables(&mut merged, tables).with_context(|| format!("Profile {}", path.display()))?;
    Ok(merged)
}

pub fn load_robot_profile(directory: &Path, name: &str) -> anyhow::Result<RobotProfile> {
    load_robot_profile_with_fragments(directory, name, &[])
}

pub fn load_robot_profile_with_fragments(
    directory: &Path,
    name: &str,
    fragments: &[&str],
) -> anyhow::Result<RobotProfile> {
    let absolute_directory;
    let directory = if directory.is_absolute() {
        directory
    } else {
        absolute_directory = std::env::current_dir()?.join(directory);
        &absolute_directory
    };
    let mut tables = profile_tables(directory, name, 0)?;
    for fragment in fragments {
        merge_tables(&mut tables, profile_tables(directory, fragment, 0)?)?;
    }
    let repository_root = directory.parent().unwrap_or(Path::new("."));
    robot_assembly::apply_robot_assembly(&mut tables, repository_root)
        .with_context(|| format!("Profile {name}"))?;
    let parsed: ProfileTables = toml::Value::Table(tables)
        .try_into()
        .with_context(|| format!("Profile {name} does not match the profile schema"))?;
    let profile = validated(parsed, repository_root).with_context(|| format!("Profile {name}"))?;
    Ok(profile)
}

fn positive_and_finite(values: &[f64]) -> bool {
    values.iter().all(|value| value.is_finite() && *value > 0.0)
}

fn check_motion_rates(
    motion: &MotionRequestLimits,
    trajectory: &TrajectoryLimits,
) -> anyhow::Result<()> {
    ensure!(
        positive_and_finite(&[
            trajectory.acceleration_limit,
            trajectory.jerk_limit,
            motion.default_joint_speed,
            motion.max_joint_speed,
        ]),
        "Motion rates must be positive and finite"
    );
    Ok(())
}

fn check_limits(tables: &ProfileTables) -> anyhow::Result<()> {
    check_motion_rates(&tables.motion, &tables.trajectory)?;
    let tracking = &tables.tracking;
    ensure!(
        positive_and_finite(&[
            tables.control.frequency_hertz,
            tables.control.loop_deadline_seconds,
            tracking.following_lag_seconds,
            tracking.static_margin_radians,
            tracking.settled_error_radians,
            tracking.settle_dwell_seconds,
            tracking.settle_timeout_seconds,
        ]) && positive_and_finite(&tables.effort.joint_effort_limits),
        "Rates, limits and timings must be positive and finite"
    );
    hebbian_rua_controller::config::validate_load_calibration(
        Some(tables.effort.unit),
        tables
            .effort
            .reported_load_percent_per_radian_of_lead
            .as_deref(),
        tables.joint_names.len(),
    )?;
    ensure!(
        tables.joint_limit_recovery_tolerance_radians.is_finite()
            && tables.joint_limit_recovery_tolerance_radians >= 0.0
            && tables
                .self_collision_penetration_tolerance_meters
                .is_finite()
            && tables.self_collision_penetration_tolerance_meters >= 0.0
            && tables.surface_guard.leeway_meters.is_finite()
            && tables.surface_guard.leeway_meters >= 0.0
            && tables.surface_guard.surface_height_meters.is_finite(),
        "Tolerances must be finite and nonnegative"
    );
    if let Some(gripper) = &tables.gripper {
        ensure!(
            gripper.closed_position_radians.is_finite()
                && gripper.open_position_radians.is_finite(),
            "Gripper open and closed positions must be finite"
        );
        ensure!(
            positive_and_finite(&[
                gripper.force_fraction,
                gripper.position_tolerance_radians,
                gripper.contact_dwell_seconds,
            ]) && gripper.force_fraction <= 1.0,
            "Gripper tolerances and force fraction must be positive; the force at most 1"
        );
    }
    Ok(())
}

fn resolve(repository_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        repository_root.join(path)
    }
}

fn check_rest_reference(tables: &ProfileTables) -> anyhow::Result<()> {
    let joint_count = tables.joint_names.len();
    if let Some(reference) = &tables.rest_reference {
        ensure!(
            reference.joint_positions_radians.len() == joint_count
                && reference.joint_tolerances_radians.len() == joint_count
                && reference
                    .joint_positions_radians
                    .iter()
                    .all(|value| value.is_finite())
                && reference
                    .joint_tolerances_radians
                    .iter()
                    .all(|value| value.is_finite() && *value > 0.0),
            "Rest reference needs one finite position and positive tolerance per joint"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ControlGroupName(String);

impl std::str::FromStr for ControlGroupName {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::validate(name)?;
        Ok(Self(name.to_owned()))
    }
}

impl ControlGroupName {
    fn validate(name: &str) -> anyhow::Result<()> {
        ensure!(
            !name.is_empty()
                && name.bytes().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, b'_' | b'-')
                }),
            "Invalid control group name {name:?}: use letters, digits, underscores or hyphens"
        );
        Ok(())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub fn validate_control_group_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<()> {
    let mut unique_names = HashSet::new();
    for name in names {
        ControlGroupName::validate(name)?;
        ensure!(
            unique_names.insert(name),
            "Duplicate control group name {name:?}"
        );
    }
    Ok(())
}

fn validate_driver(tables: &mut ProfileTables) -> anyhow::Result<Driver> {
    ensure!(
        tables.driver == DriverKind::Backend || tables.backends.is_empty(),
        "[backends] requires driver = \"backend\""
    );
    let uses_feetech = tables.driver == DriverKind::Feetech
        || tables
            .backends
            .values()
            .any(|backend| backend.name == hebbian_rua_so101::FEETECH_BACKEND_NAME);
    ensure!(
        !uses_feetech || tables.tool_frame.is_some(),
        "Feetech profiles require a tool_frame"
    );
    ensure!(
        !uses_feetech || tables.effort.unit == EffortUnit::PercentOfRatedLoad,
        "Feetech effort limits must use percent_of_rated_load"
    );
    let driver = match (tables.driver, &tables.feetech) {
        (DriverKind::Simulator, None) => Driver::Simulator,
        (DriverKind::Feetech, Some(settings)) => {
            settings.validate_profile_mapping(
                &tables.control_groups,
                tables.joint_names.len(),
                tables.gripper.is_some(),
            )?;
            Driver::Feetech(Box::new(settings.clone()))
        }
        (DriverKind::Feetech, None) => bail!("A Feetech profile needs a [feetech] section"),
        (DriverKind::Simulator, Some(_)) => {
            bail!("A simulator profile must not contain [feetech] settings")
        }
        (DriverKind::Backend, None) => {
            ensure!(
                tables.backends.len() == tables.control_groups.len()
                    && tables
                        .control_groups
                        .iter()
                        .all(|control_group| tables.backends.contains_key(control_group)),
                "[backends] must configure exactly the control groups listed in the profile"
            );
            Driver::Backend(std::mem::take(&mut tables.backends))
        }
        (DriverKind::Backend, Some(_)) => {
            bail!("A profile with driver = \"backend\" must not contain [feetech] settings")
        }
    };
    Ok(driver)
}

fn validated_power_settings(
    driver: &Driver,
    enable: Option<EnableChecks>,
    guard: Option<GuardTiming>,
) -> anyhow::Result<Option<HardwarePowerSettings>> {
    let (enable, guard) = match (enable, guard) {
        (Some(enable), Some(guard)) => (enable, guard),
        (None, None) => {
            // ROBOT-SAFETY: An observer in the same profile cannot waive another
            // group's enable checks or independent guard.
            let required = match driver {
                Driver::Feetech(_) => true,
                Driver::Simulator => false,
                Driver::Backend(backends) => backends
                    .values()
                    .any(crate::controller_backend::needs_power_settings),
            };
            ensure!(
                !required,
                "Powered and unknown backends require both [enable] and [guard]"
            );
            return Ok(None);
        }
        (Some(_), None) | (None, Some(_)) => {
            bail!("[enable] and [guard] must be supplied together")
        }
    };
    ensure!(
        positive_and_finite(&[
            enable.preflight_drift_limit_radians,
            enable.enable_drift_limit_radians,
            guard.heartbeat_timeout_seconds,
            guard.poll_seconds,
            guard.hold_limit_seconds,
        ]),
        "[enable] and [guard] limits and timings must be positive and finite"
    );
    Ok(Some(HardwarePowerSettings { enable, guard }))
}

fn validated_tool_frame(
    tables: &ProfileTables,
    controller: ControllerKind,
) -> anyhow::Result<Option<ToolFrame>> {
    if controller == ControllerKind::Joints {
        ensure!(
            tables.tool_frame.is_none()
                && tables.jaw_closing_axis.is_none()
                && tables.jaw_yaw_roll_joint.is_none()
                && tables.gripper.is_none()
                && tables.policy.is_none(),
            "Joint-only control cannot configure a tool_frame, jaw_closing_axis, jaw_yaw_roll_joint, gripper or policy"
        );
        return Ok(None);
    }
    let link = tables
        .tool_frame
        .as_ref()
        .filter(|link| !link.trim().is_empty())
        .context("Pose control requires a tool_frame")?;
    let jaw_closing_axis = tables
        .jaw_closing_axis
        .context("Pose control requires a jaw_closing_axis")?;
    if let Some(joint) = &tables.jaw_yaw_roll_joint {
        ensure!(
            tables.joint_names.contains(joint),
            "jaw_yaw_roll_joint {joint:?} must name an arm joint"
        );
    }
    Ok(Some(ToolFrame {
        link: link.clone(),
        jaw_closing_axis,
        jaw_yaw_roll_joint: tables.jaw_yaw_roll_joint.clone(),
    }))
}

fn validated(mut tables: ProfileTables, repository_root: &Path) -> anyhow::Result<RobotProfile> {
    let joint_count = tables.joint_names.len();
    ensure!(
        !tables.control_groups.is_empty() && joint_count > 0,
        "A profile needs control groups and joints"
    );
    validate_control_group_names(tables.control_groups.iter().map(String::as_str))?;
    check_rest_reference(&tables)?;
    let controller = tables.controller.unwrap_or(if tables.tool_frame.is_some() {
        ControllerKind::Ik
    } else {
        ControllerKind::Joints
    });
    let tool_frame = validated_tool_frame(&tables, controller)?;
    let mut unique_joints = tables.joint_names.clone();
    unique_joints.sort();
    unique_joints.dedup();
    ensure!(
        unique_joints.len() == joint_count,
        "Joint names must be unique"
    );
    for (control_group, base) in &tables.base_poses {
        ensure!(
            tables.control_groups.contains(control_group),
            "Base pose for unknown control group {control_group}"
        );
        ensure!(
            base.position_meters
                .iter()
                .all(|coordinate| coordinate.is_finite())
                && base.yaw_radians.is_finite(),
            "Base pose for {control_group} must contain finite coordinates and yaw"
        );
    }
    check_limits(&tables)?;
    let driver = validate_driver(&mut tables)?;
    let power_settings = validated_power_settings(&driver, tables.enable, tables.guard)?;
    let mut motion = tables.motion;
    let mut control = tables.control;
    let policy = match (controller, tables.policy) {
        (ControllerKind::Joints | ControllerKind::Ik, _) => None,
        (ControllerKind::Policy, Some(policy)) => {
            // CONSTRAINT: The selected policy runs at its own rate and speed.
            control.frequency_hertz = hebbian_rua_controller::policy::profile_frequency_hertz(
                policy.kind,
                tables.control_groups.len(),
                &tables.joint_names,
                !tables.base_poses.is_empty(),
            )?;
            motion.max_joint_speed = policy.max_joint_speed;
            Some(PolicySettings {
                onnx: policy.onnx.map(|onnx| resolve(repository_root, &onnx)),
                ..policy
            })
        }
        (ControllerKind::Policy, None) => bail!("Learned control requires a [policy] section"),
    };
    Ok(RobotProfile {
        name: tables.name,
        description: tables.description,
        joint_limit_recovery_tolerance_radians: tables.joint_limit_recovery_tolerance_radians,
        self_collision_penetration_tolerance_meters: tables
            .self_collision_check
            .then_some(tables.self_collision_penetration_tolerance_meters),
        allowed_collision_pairs: tables.allowed_collision_pairs,
        policy,
        driver,
        control_groups: tables.control_groups,
        urdf: resolve(repository_root, &tables.urdf),
        urdf_naming: tables.urdf_naming,
        cameras: tables.cameras,
        usb_cameras: BTreeMap::new(),
        base_poses: tables.base_poses,
        joint_names: tables.joint_names,
        rest_reference: tables.rest_reference,
        tool_frame,
        control,
        tracking: tables.tracking,
        trajectory: tables.trajectory,
        motion,
        power_settings,
        effort: tables.effort,
        surface_guard: tables.surface_guard,
        gripper: tables.gripper,
    })
}

#[cfg(test)]
mod tests;
