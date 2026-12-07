use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use hebbian_rua_core::config::ControllerConfig;

pub(crate) const DEFAULT_STAND_IN_LAG_SECONDS: f64 = 0.05;

pub(crate) fn load_config(path: &Path) -> anyhow::Result<ControllerConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read the config {}", path.display()))?;
    ControllerConfig::parse(&text).with_context(|| format!("Invalid config {}", path.display()))
}

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{bail, ensure};
use hebbian_rua_core::config::{ControllerConfigInput, FeetechConfig};
use hebbian_rua_core::so101::discovery::{
    ControllerMatch, ControllerSerial, default_arm_config_directory, discover,
};
use hebbian_rua_server::controller_bootstrap::{mesh_paths, relative_asset};
use hebbian_rua_server::controller_grpc::{fetch_controller_configuration, wire::AssignedArm};

pub(crate) struct DownloadedArms {
    pub arms: Vec<(String, PathBuf)>,
    pub id: uuid::Uuid,
    _directory: tempfile::TempDir,
}

pub(crate) fn download_arms(
    endpoint: &tonic::transport::Endpoint,
    credential: &str,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<DownloadedArms> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let configuration = runtime
        .block_on(fetch_controller_configuration(endpoint.clone(), credential))
        .context("Cannot fetch the assigned controller configuration")?;
    hebbian_rua_core::profile::validate_arm_names(
        configuration.arms.iter().map(|arm| arm.name.as_str()),
    )?;
    ensure!(
        !configuration.arms.is_empty(),
        "The assigned configuration has no arms"
    );
    let id = uuid::Uuid::from_slice(&configuration.configuration_id)
        .context("Invalid controller configuration ID")?;
    let directory = tempfile::tempdir()?;
    let arms = configuration
        .arms
        .into_iter()
        .map(|arm| {
            let name = arm.name.clone();
            let path = install_arm(arm, directory.path(), wait_for_usb)
                .with_context(|| format!("Cannot set up assigned arm {name}"))?;
            Ok((name, path))
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(DownloadedArms {
        arms,
        id,
        _directory: directory,
    })
}

fn install_arm(
    arm: AssignedArm,
    directory: &Path,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<PathBuf> {
    let directory = directory.join(arm.name);
    let assets_directory = directory.join("assets");
    std::fs::create_dir_all(&assets_directory)?;
    let mut paths = BTreeSet::new();
    for asset in arm.assets {
        let path = relative_asset(&asset.path)?;
        ensure!(paths.insert(path.to_owned()), "Duplicate controller asset");
        let destination = assets_directory.join(path);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(destination, asset.content)?;
    }
    let mut input: ControllerConfigInput = serde_json::from_slice(&arm.config_json)?;
    ensure!(
        input.urdf == "model.urdf" && paths.contains(Path::new("model.urdf")),
        "Assigned arm is missing its URDF"
    );
    let urdf = assets_directory.join("model.urdf");
    let model = urdf_rs::read_file(&urdf)?;
    for mesh in mesh_paths(&model) {
        ensure!(
            paths.contains(relative_asset(mesh)?),
            "Assigned arm is missing a URDF mesh"
        );
    }
    input.urdf = urdf.to_string_lossy().into_owned();
    if let Some(policy) = &mut input.policy {
        ensure!(
            policy.onnx == "policy.onnx" && paths.contains(Path::new("policy.onnx")),
            "Assigned arm is missing its policy model"
        );
        policy.onnx = assets_directory
            .join("policy.onnx")
            .to_string_lossy()
            .into_owned();
    }
    input.trace_directory = hebbian_rua_core::config::default_trace_directory();
    resolve_usb(&mut input, arm.usb_serial.as_deref(), wait_for_usb)?;
    let config_path = directory.join("arm.json");
    std::fs::write(&config_path, serde_json::to_vec(&input)?)?;
    Ok(config_path)
}

fn resolve_usb(
    input: &mut ControllerConfigInput,
    expected: Option<&str>,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<()> {
    if let Some(backend) = &mut input.backend {
        ensure!(
            backend.name == "feetech",
            "Automatic setup supports Feetech hardware; supply --arm for this backend"
        );
        let mut config: FeetechConfig = serde_json::from_value(backend.settings.clone())?;
        config.port = assigned_port(expected, wait_for_usb)?;
        backend.settings = serde_json::to_value(config)?;
    } else if let Some(config) = &mut input.feetech {
        config.port = assigned_port(expected, wait_for_usb)?;
    }
    Ok(())
}

fn assigned_port(
    expected: Option<&str>,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<String> {
    let expected = expected.context("The server must assign a USB adapter serial for this arm")?;
    let expected = ControllerSerial::parse(expected)?;
    let directory = default_arm_config_directory()?;
    // WHY: Poll locally before refetching the assignment so missing adapters
    // don't make idle controllers continually download model and policy files.
    let deadline = Instant::now() + Duration::from_mins(1);
    let mut reported_wait = false;
    loop {
        let candidates = discover(&directory)?;
        let selection = select_usb_port(&expected, &candidates).map(str::to_owned);
        if let Err(error) = &selection
            && error.is::<MissingUsbAdapter>()
            && wait_for_usb.is_some_and(|shutdown| !shutdown.load(Ordering::Acquire))
            && Instant::now() < deadline
        {
            if !reported_wait {
                eprintln!("Waiting for USB adapter {}", expected.as_str());
                reported_wait = true;
            }
            std::thread::sleep(Duration::from_secs(1));
        } else {
            return selection;
        }
    }
}

#[derive(Debug)]
pub(crate) struct MissingUsbAdapter(String);

impl std::fmt::Display for MissingUsbAdapter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "USB adapter {} is not connected", self.0)
    }
}

impl std::error::Error for MissingUsbAdapter {}

fn select_usb_port<'a>(
    expected: &ControllerSerial,
    candidates: &'a [ControllerMatch],
) -> anyhow::Result<&'a str> {
    if candidates.iter().any(|candidate| {
        matches!(candidate, ControllerMatch::AmbiguousSerial { serial, .. } if serial == expected)
    }) {
        bail!("USB adapter serial {} identifies multiple ports", expected.as_str());
    }
    let mut ports = candidates.iter().filter_map(|candidate| match candidate {
        ControllerMatch::Registered { controller, .. }
        | ControllerMatch::Unregistered { controller }
            if &controller.serial == expected =>
        {
            Some(controller.port.as_str())
        }
        _ => None,
    });
    let port = ports
        .next()
        .ok_or_else(|| MissingUsbAdapter(expected.as_str().to_owned()))?;
    if ports.next().is_some() {
        bail!(
            "USB adapter serial {} identifies multiple ports",
            expected.as_str()
        );
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_rua_core::{
        profile::{JointLimitSource, controller_config_input, load_robot_profile},
        so101::discovery::UsbController,
    };
    use hebbian_rua_server::controller_grpc::wire::ModelAsset;

    fn bundle() -> anyhow::Result<AssignedArm> {
        let profiles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../profiles");
        let profile = load_robot_profile(&profiles, "so101-sim-only-no-real-arm")?;
        let mut config =
            controller_config_input(&profile, "arm", JointLimitSource::Urdf, &profiles)?;
        let urdf = Path::new(&config.urdf);
        let model = urdf_rs::read_file(urdf)?;
        let model_directory = urdf.parent().context("URDF has no model directory")?;
        let mut assets = vec![ModelAsset {
            path: "model.urdf".into(),
            content: std::fs::read(urdf)?,
        }];
        for mesh in mesh_paths(&model) {
            assets.push(ModelAsset {
                path: mesh.into(),
                content: std::fs::read(model_directory.join(mesh))?,
            });
        }
        config.urdf = "model.urdf".into();
        Ok(AssignedArm {
            name: "arm".into(),
            config_json: serde_json::to_vec(&config)?,
            usb_serial: None,
            assets,
        })
    }

    #[test]
    fn the_downloaded_model_loads_from_its_local_directory() -> anyhow::Result<()> {
        let destination = tempfile::tempdir()?;
        let config = load_config(&install_arm(bundle()?, destination.path(), None)?)?;
        let urdf = destination.path().join("arm/assets/model.urdf");
        assert_eq!(Path::new(&config.urdf), urdf);
        let model = urdf_rs::read_file(&urdf)?;
        let directory = urdf.parent().context("Expected a model directory")?;
        let meshes = mesh_paths(&model);
        assert!(!meshes.is_empty() && meshes.iter().all(|mesh| directory.join(mesh).is_file()));
        Ok(())
    }

    #[test]
    fn policy_path_points_to_the_downloaded_file() -> anyhow::Result<()> {
        let destination = tempfile::tempdir()?;
        let mut assigned = bundle()?;
        let mut config: serde_json::Value = serde_json::from_slice(&assigned.config_json)?;
        config["policy"] = serde_json::json!({
            "kind": "so101_pose_v1",
            "onnx": "policy.onnx",
            "reach_deadline_seconds": 10.0,
            "settle_dwell_seconds": 0.2,
            "settled_velocity_radians_per_second": 0.1,
            "preview_lag_seconds": 0.1,
            "stall_seconds": 2.0,
            "tool_link": "gripper",
            "position_tolerance_meters": 0.01,
            "orientation_tolerance_radians": 0.1
        });
        assigned.config_json = serde_json::to_vec(&config)?;
        let content = b"policy bytes";
        assigned.assets.push(ModelAsset {
            path: "policy.onnx".into(),
            content: content.to_vec(),
        });
        let installed = install_arm(assigned, destination.path(), None)?;
        let local: ControllerConfigInput = serde_json::from_slice(&std::fs::read(installed)?)?;
        let policy = local
            .policy
            .context("Expected the downloaded policy reference")?;
        assert_eq!(
            Path::new(&policy.onnx),
            destination.path().join("arm/assets/policy.onnx")
        );
        assert_eq!(std::fs::read(policy.onnx)?, content);
        Ok(())
    }

    #[test]
    fn missing_and_duplicate_assets_prevent_setup() -> anyhow::Result<()> {
        let valid = bundle()?;
        let mut missing = valid.clone();
        missing.assets.truncate(1);
        let mut duplicate = valid;
        duplicate.assets.push(duplicate.assets[0].clone());
        for (assigned, error_message) in [
            (missing, "Assigned arm is missing a URDF mesh"),
            (duplicate, "Duplicate controller asset"),
        ] {
            let destination = tempfile::tempdir()?;
            let result = install_arm(assigned, destination.path(), None);
            assert_eq!(
                result.err().as_ref().map(ToString::to_string).as_deref(),
                Some(error_message)
            );
            assert!(!destination.path().join("arm/arm.json").exists());
        }
        Ok(())
    }

    #[test]
    fn selects_only_a_unique_port_for_the_assigned_usb_serial() -> anyhow::Result<()> {
        let expected = ControllerSerial::parse("ARM_A")?;
        let candidate = |serial: ControllerSerial, port: &str| ControllerMatch::Unregistered {
            controller: UsbController {
                serial,
                port: port.into(),
            },
        };
        let mut candidates = vec![candidate(ControllerSerial::parse("ARM_B")?, "/dev/other")];
        assert!(select_usb_port(&expected, &candidates).is_err());
        candidates.push(candidate(expected.clone(), "/dev/matched"));
        assert_eq!(select_usb_port(&expected, &candidates)?, "/dev/matched");
        candidates.push(candidate(expected.clone(), "/dev/duplicate"));
        assert!(select_usb_port(&expected, &candidates).is_err());
        let ambiguous = ControllerMatch::AmbiguousSerial {
            serial: expected.clone(),
            ports: vec!["/dev/matched".into(), "/dev/duplicate".into()],
        };
        assert!(select_usb_port(&expected, &[ambiguous]).is_err());
        Ok(())
    }
}
