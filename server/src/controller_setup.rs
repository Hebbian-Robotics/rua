use std::path::Path;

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
            let path = install_arm(arm, directory.path())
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

fn install_arm(arm: AssignedArm, directory: &Path) -> anyhow::Result<PathBuf> {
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
    resolve_usb(&mut input, arm.usb_serial.as_deref())?;
    let config_path = directory.join("arm.json");
    std::fs::write(&config_path, serde_json::to_vec(&input)?)?;
    Ok(config_path)
}

fn resolve_usb(input: &mut ControllerConfigInput, expected: Option<&str>) -> anyhow::Result<()> {
    if let Some(backend) = &mut input.backend {
        ensure!(
            backend.name == "feetech",
            "Automatic setup supports Feetech hardware; supply --arm for this backend"
        );
        let mut config: FeetechConfig = serde_json::from_value(backend.settings.clone())?;
        config.port = assigned_port(expected)?;
        backend.settings = serde_json::to_value(config)?;
    } else if let Some(config) = &mut input.feetech {
        config.port = assigned_port(expected)?;
    }
    Ok(())
}

fn assigned_port(expected: Option<&str>) -> anyhow::Result<String> {
    let expected = expected.context("The server must assign a USB adapter serial for this arm")?;
    let expected = ControllerSerial::parse(expected)?;
    let candidates = discover(&default_arm_config_directory()?)?;
    let mut ports = candidates
        .into_iter()
        .filter_map(|candidate| match candidate {
            ControllerMatch::Registered { controller, .. }
            | ControllerMatch::Unregistered { controller }
                if controller.serial == expected =>
            {
                Some(controller.port)
            }
            _ => None,
        });
    let port = ports.next().with_context(|| {
        format!(
            "USB adapter {} is not connected or its serial is ambiguous",
            expected.as_str()
        )
    })?;
    if ports.next().is_some() {
        bail!(
            "USB adapter serial {} identifies multiple ports",
            expected.as_str()
        );
    }
    Ok(port)
}
