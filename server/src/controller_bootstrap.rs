use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_rua_core::config::ControllerConfigInput;
use prost::Message;
use sha2::{Digest, Sha256};

use crate::controller_grpc::wire::{AssignedArm, ControllerConfiguration, ModelAsset};

pub(crate) const CONFIGURATION_LIMIT: usize = 32 * 1024 * 1024;
const ASSET_LIMIT: usize = CONFIGURATION_LIMIT - 1024 * 1024;

pub(crate) struct PublishedConfiguration {
    bundle: ControllerConfiguration,
    pub id: uuid::Uuid,
}

impl PublishedConfiguration {
    pub fn load(
        mut arms: Vec<(String, PathBuf)>,
        usb_serials: &BTreeMap<String, String>,
    ) -> anyhow::Result<Self> {
        let mut storage = AssetStorage::Transfer {
            remaining: ASSET_LIMIT,
        };
        let (arms, id) = build_configuration(&mut arms, usb_serials, &mut storage)?;
        let bundle = ControllerConfiguration {
            arms,
            configuration_id: id.as_bytes().to_vec(),
        };
        Ok(Self { bundle, id })
    }

    pub fn bundle(&self) -> ControllerConfiguration {
        self.bundle.clone()
    }
}

#[doc(hidden)]
pub fn local_configuration_id(arms: &[(String, PathBuf)]) -> anyhow::Result<uuid::Uuid> {
    let mut arms = arms.to_vec();
    let (_, id) = build_configuration(&mut arms, &BTreeMap::new(), &mut AssetStorage::Local)?;
    Ok(id)
}

enum AssetStorage {
    Local,
    Transfer { remaining: usize },
}

impl AssetStorage {
    fn read(&mut self, path: &Path) -> anyhow::Result<Vec<u8>> {
        let mut file =
            std::fs::File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
        match self {
            Self::Local => {
                let mut content = Vec::new();
                file.read_to_end(&mut content)?;
                Ok(content)
            }
            Self::Transfer { remaining } => {
                let mut content = Vec::new();
                file.take(u64::try_from(*remaining)? + 1)
                    .read_to_end(&mut content)?;
                *remaining = remaining
                    .checked_sub(content.len())
                    .context("Controller configuration exceeds the transfer limit")?;
                Ok(content)
            }
        }
    }

    fn resolve_mesh(&self, root: &Path, asset: &str) -> anyhow::Result<PathBuf> {
        match self {
            Self::Local => Ok(root.join(asset)),
            Self::Transfer { .. } => {
                let path = root.join(relative_asset(asset)?).canonicalize()?;
                ensure!(
                    path.starts_with(root),
                    "Robot asset escapes its model directory"
                );
                Ok(path)
            }
        }
    }

    fn collect(
        &mut self,
        name: &str,
        path: &Path,
        bundle: &mut Vec<ModelAsset>,
    ) -> anyhow::Result<ModelAsset> {
        let content = match self {
            Self::Local => {
                let mut digest = Sha256::new();
                let mut file = std::fs::File::open(path)
                    .with_context(|| format!("Cannot open {}", path.display()))?;
                std::io::copy(&mut file, &mut digest)?;
                return Ok(ModelAsset {
                    path: name.into(),
                    content: digest.finalize().to_vec(),
                });
            }
            Self::Transfer { .. } => self.read(path)?,
        };
        let fingerprint = fingerprint_asset(name, &content);
        bundle.push(ModelAsset {
            path: name.into(),
            content,
        });
        Ok(fingerprint)
    }
}

fn fingerprint_asset(name: &str, content: &[u8]) -> ModelAsset {
    ModelAsset {
        path: name.into(),
        content: Sha256::digest(content).to_vec(),
    }
}

fn build_configuration(
    arms: &mut [(String, PathBuf)],
    usb_serials: &BTreeMap<String, String>,
    storage: &mut AssetStorage,
) -> anyhow::Result<(Vec<AssignedArm>, uuid::Uuid)> {
    arms.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let mut digest = Sha256::new();
    digest.update(b"rua.controller.configuration.v1\0");
    let mut bundle = Vec::new();
    for (name, path) in arms {
        let (arm, fingerprints) = build_arm(name, path, usb_serials.get(name).cloned(), storage)
            .with_context(|| format!("Cannot prepare configuration for arm {name}"))?;
        let material = AssignedArm {
            name: arm.name.clone(),
            config_json: arm.config_json.clone(),
            usb_serial: arm.usb_serial.clone(),
            assets: fingerprints,
        };
        let mut encoded = Vec::new();
        material.encode_length_delimited(&mut encoded)?;
        digest.update(encoded);
        bundle.push(arm);
    }
    let digest = digest.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Ok((bundle, uuid::Builder::from_custom_bytes(bytes).into_uuid()))
}

fn build_arm(
    name: &str,
    config_path: &Path,
    usb_serial: Option<String>,
    storage: &mut AssetStorage,
) -> anyhow::Result<(AssignedArm, Vec<ModelAsset>)> {
    let mut config: ControllerConfigInput = serde_json::from_slice(&storage.read(config_path)?)?;
    let urdf = Path::new(&config.urdf);
    let model_root = urdf
        .canonicalize()?
        .parent()
        .context("URDF has no model directory")?
        .to_path_buf();
    let urdf_xml = storage.read(urdf)?;
    let model = urdf_rs::read_from_string(std::str::from_utf8(&urdf_xml)?)?;
    let mut fingerprints = vec![fingerprint_asset("model.urdf", &urdf_xml)];
    let mut assets = Vec::new();
    if matches!(storage, AssetStorage::Transfer { .. }) {
        assets.push(ModelAsset {
            path: "model.urdf".into(),
            content: urdf_xml,
        });
    }
    for asset in mesh_paths(&model) {
        let path = storage.resolve_mesh(&model_root, asset)?;
        fingerprints.push(storage.collect(asset, &path, &mut assets)?);
    }
    config.urdf = "model.urdf".into();
    if let Some(policy) = &mut config.policy {
        fingerprints.push(storage.collect("policy.onnx", Path::new(&policy.onnx), &mut assets)?);
        policy.onnx = "policy.onnx".into();
    }
    config.trace_directory = hebbian_rua_core::config::default_trace_directory();
    let arm = AssignedArm {
        name: name.into(),
        config_json: serde_json::to_vec(&config)?,
        usb_serial,
        assets,
    };
    Ok((arm, fingerprints))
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
