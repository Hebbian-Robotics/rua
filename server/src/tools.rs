use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context;
use hebbian_rua_controller::robot::Robot;
use hebbian_rua_server::profile;
use serde::Deserialize;

use crate::controller_setup::load_config;

pub(crate) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> anyhow::Result<T> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("Cannot read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("Cannot parse {}", path.display()))
}

pub(crate) fn check_control_group(config_path: &Path) -> anyhow::Result<()> {
    let config = load_config(config_path)?;
    (crate::controller_backend::hardware(&config)?.inspect)(&config)
}

#[derive(Deserialize)]
struct RobotProbe {
    urdf: PathBuf,
    driven_joints: Vec<String>,
    samples: Vec<Vec<f64>>,
}

pub(crate) fn probe_robot(trace_path: &Path) -> anyhow::Result<()> {
    let probe: RobotProbe = read_json(trace_path)?;
    let robot = Robot::load(&probe.urdf, &probe.driven_joints)?;
    let lowest = probe
        .samples
        .iter()
        .map(|joints| robot.lowest_point(joints))
        .collect::<anyhow::Result<Vec<f64>>>()?;
    println!("{}", serde_json::json!(lowest));
    Ok(())
}

pub(crate) fn replay_policy(trace_path: &Path) -> anyhow::Result<()> {
    let results = hebbian_rua_so101::replay::replay_policy(&read_json(trace_path)?)?;
    println!("{}", serde_json::to_string(&results)?);
    Ok(())
}

pub(crate) fn disable_control_group(config_path: &Path) -> anyhow::Result<()> {
    let config = load_config(config_path)?;
    (crate::controller_backend::hardware(&config)?.disable)(&config)
}

pub(crate) fn check_config(config_path: &Path) -> anyhow::Result<()> {
    let config = load_config(config_path)?;
    crate::controller_backend::validate_backend(&config)
        .with_context(|| format!("Invalid config {}", config_path.display()))
}

pub(crate) fn print_profile_config(
    profile_name: &str,
    selection: &crate::controller_backend::discovery::SelectionArguments,
    control_group: &str,
    profile_directory: Option<&Path>,
    urdf_limits: bool,
) -> anyhow::Result<()> {
    let directory = match profile_directory {
        Some(directory) => directory.to_owned(),
        None => profile::default_profile_directory()?,
    };
    let robot_profile = if profile_name == "auto" {
        selection.select(&directory)?
    } else {
        anyhow::ensure!(
            !selection.is_explicit(),
            "Device selection requires --profile auto"
        );
        profile::load_robot_profile(&directory, profile_name)?
    };
    let joint_limits = if urdf_limits {
        profile::JointLimitSource::Urdf
    } else {
        profile::JointLimitSource::Calibration
    };
    let config = profile::controller_config(&robot_profile, control_group, joint_limits, None)?;
    crate::controller_backend::validate_backend(&config)?;
    println!("{}", serde_json::to_string_pretty(&config)?);
    Ok(())
}

pub(crate) fn run_guard(config_path: &Path, controller_pid: u32) -> anyhow::Result<()> {
    let config = hebbian_rua_controller::config::ControllerConfig::try_from(
        crate::controller_setup::read_config(config_path)?,
    )?;
    let outcome = (crate::controller_backend::hardware(&config)?.guard)(&config, controller_pid)?;
    let _ = writeln!(
        std::io::stderr().lock(),
        "{}",
        serde_json::json!({ "guard": outcome.to_string() })
    );
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum SchemaKind {
    Observation,
    SimPlant,
    GroupConfiguration,
    OpenApi,
}

pub(crate) fn print_schema(kind: SchemaKind) {
    let schema = match kind {
        SchemaKind::GroupConfiguration => hebbian_rua_schema::group_configuration_json(),
        SchemaKind::Observation => hebbian_rua_schema::observation_json(),
        SchemaKind::SimPlant => hebbian_rua_schema::sim_plant_json(),
        SchemaKind::OpenApi => hebbian_rua_schema::openapi_json(env!("CARGO_PKG_VERSION")),
    };
    print!("{schema}");
}
