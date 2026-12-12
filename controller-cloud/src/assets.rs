use anyhow::ensure;
use hebbian_rua_controller::config::ControllerConfigInput;
use std::collections::BTreeSet;
use std::path::{Component, Path};

use crate::wire::AssignedArm;

#[doc(hidden)]
#[must_use]
pub fn mesh_paths(model: &urdf_rs::Robot) -> BTreeSet<&str> {
    let mut meshes = BTreeSet::new();
    for link in &model.links {
        for geometry in link
            .visual
            .iter()
            .map(|visual| &visual.geometry)
            .chain(link.collision.iter().map(|collision| &collision.geometry))
        {
            if let urdf_rs::Geometry::Mesh { filename, .. } = geometry {
                meshes.insert(filename.trim_start_matches("package://"));
            }
        }
    }
    meshes
}

#[doc(hidden)]
pub fn relative_asset(asset: &str) -> anyhow::Result<&Path> {
    let path = Path::new(asset);
    ensure!(
        !asset.is_empty()
            && !asset.contains(['\\', ':'])
            && asset
                .split('/')
                .all(|segment| !matches!(segment, "" | "." | ".."))
            && path
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "Invalid relative controller asset path"
    );
    Ok(path)
}

pub fn install_assets(arm: AssignedArm, directory: &Path) -> anyhow::Result<ControllerConfigInput> {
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
    Ok(input)
}
