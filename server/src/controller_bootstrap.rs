use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_rua_core::config::ControllerConfigInput;

use crate::controller_grpc::wire::{AssignedArm, ControllerConfiguration, ModelAsset};

pub(crate) const CONFIGURATION_LIMIT: usize = 32 * 1024 * 1024;
const ASSET_LIMIT: usize = CONFIGURATION_LIMIT - 1024 * 1024;

pub(crate) struct PublishedConfiguration {
    pub arms: Vec<(String, PathBuf)>,
    pub usb_serials: BTreeMap<String, String>,
    pub id: uuid::Uuid,
}

impl PublishedConfiguration {
    pub fn read(&self) -> anyhow::Result<ControllerConfiguration> {
        let mut byte_budget = ASSET_LIMIT;
        let arms = self
            .arms
            .iter()
            .map(|(name, path)| {
                build_arm(
                    name,
                    path,
                    self.usb_serials.get(name).cloned(),
                    &mut byte_budget,
                )
                .with_context(|| format!("Cannot prepare configuration for arm {name}"))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(ControllerConfiguration {
            arms,
            configuration_id: self.id.as_bytes().to_vec(),
        })
    }
}

fn read_asset(path: &Path, remaining: &mut usize) -> anyhow::Result<Vec<u8>> {
    let mut content = Vec::new();
    std::fs::File::open(path)
        .with_context(|| format!("Cannot open {}", path.display()))?
        .take(u64::try_from(*remaining)? + 1)
        .read_to_end(&mut content)?;
    *remaining = remaining
        .checked_sub(content.len())
        .context("Controller configuration exceeds the transfer limit")?;
    Ok(content)
}

fn build_arm(
    name: &str,
    config_path: &Path,
    usb_serial: Option<String>,
    remaining: &mut usize,
) -> anyhow::Result<AssignedArm> {
    let mut config: ControllerConfigInput =
        serde_json::from_slice(&read_asset(config_path, remaining)?)?;
    let urdf = Path::new(&config.urdf);
    let model_root = urdf
        .canonicalize()?
        .parent()
        .context("URDF has no model directory")?
        .to_path_buf();
    let urdf_xml = read_asset(urdf, remaining)?;
    let model = urdf_rs::read_from_string(std::str::from_utf8(&urdf_xml)?)?;
    let mut assets = vec![ModelAsset {
        path: "model.urdf".into(),
        content: urdf_xml,
    }];
    for asset in mesh_paths(&model) {
        let relative = relative_asset(asset)?;
        let path = model_root.join(relative).canonicalize()?;
        ensure!(
            path.starts_with(&model_root),
            "Robot asset escapes its model directory"
        );
        assets.push(ModelAsset {
            path: asset.into(),
            content: read_asset(&path, remaining)?,
        });
    }
    config.urdf = "model.urdf".into();
    if let Some(policy) = &mut config.policy {
        assets.push(ModelAsset {
            path: "policy.onnx".into(),
            content: read_asset(Path::new(&policy.onnx), remaining)?,
        });
        policy.onnx = "policy.onnx".into();
    }
    config.trace_directory = hebbian_rua_core::config::default_trace_directory();
    Ok(AssignedArm {
        name: name.into(),
        config_json: serde_json::to_vec(&config)?,
        usb_serial,
        assets,
    })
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
