use anyhow::{Context, ensure};
use hebbian_rua_controller::config::ControllerConfigInput;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Component, Path};

use crate::wire::{AssignedControlGroup, ControllerModel};

impl AssignedControlGroup {
    pub fn expected_model_digest(&self) -> anyhow::Result<[u8; 32]> {
        self.model_digest
            .as_slice()
            .try_into()
            .context("Invalid assigned controller model digest")
    }
}

impl ControllerModel {
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        model_digest(
            self.assets
                .iter()
                .map(|asset| (asset.path.as_str(), Sha256::digest(&asset.content).into())),
        )
    }
}

// WHY: Local controllers can stream large meshes into individual hashes.
// Remote controllers verify the downloaded model with the same ordered hashes.
#[must_use]
pub fn model_digest<'a>(assets: impl IntoIterator<Item = (&'a str, [u8; 32])>) -> [u8; 32] {
    let mut digest = Sha256::new_with_prefix(b"rua.controller.model.v1\0");
    for (path, fingerprint) in assets {
        digest.update((path.len() as u64).to_be_bytes());
        digest.update(path.as_bytes());
        digest.update(fingerprint);
    }
    digest.finalize().into()
}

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

pub fn install_assets(
    config_json: &[u8],
    model: ControllerModel,
    directory: &Path,
) -> anyhow::Result<ControllerConfigInput> {
    let assets_directory = directory.join("assets");
    std::fs::create_dir_all(&assets_directory)?;
    let mut paths = BTreeSet::new();
    for asset in model.assets {
        let path = relative_asset(&asset.path)?;
        ensure!(paths.insert(path.to_owned()), "Duplicate controller asset");
        let destination = assets_directory.join(path);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(destination, asset.content)?;
    }
    let mut input: ControllerConfigInput = serde_json::from_slice(config_json)?;
    ensure!(
        input.urdf == "model.urdf" && paths.contains(Path::new("model.urdf")),
        "Assigned control group is missing its URDF"
    );
    let urdf = assets_directory.join("model.urdf");
    let model = urdf_rs::read_file(&urdf)?;
    for mesh in mesh_paths(&model) {
        ensure!(
            paths.contains(relative_asset(mesh)?),
            "Assigned control group is missing a URDF mesh"
        );
    }
    input.urdf = urdf.to_string_lossy().into_owned();
    if let Some(policy) = &mut input.policy {
        ensure!(
            policy.onnx == "policy.onnx" && paths.contains(Path::new("policy.onnx")),
            "Assigned control group is missing its policy model"
        );
        policy.onnx = assets_directory
            .join("policy.onnx")
            .to_string_lossy()
            .into_owned();
    }
    Ok(input)
}
