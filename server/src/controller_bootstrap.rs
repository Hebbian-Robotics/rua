use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_rua_core::config::ControllerConfigInput;
use prost::Message;
use sha2::{Digest, Sha256};

use crate::controller_grpc::wire::{
    AssignedArm, ControllerConfiguration, ControllerModel, ModelAsset,
};

pub(crate) use hebbian_rua_controller_cloud::CONFIGURATION_LIMIT;
pub use hebbian_rua_controller_cloud::assets::{mesh_paths, relative_asset};
const ASSET_LIMIT: usize = CONFIGURATION_LIMIT - 1024 * 1024;

pub(crate) struct PublishedConfiguration {
    bundle: ControllerConfiguration,
    pub id: uuid::Uuid,
    pub attachment_id: uuid::Uuid,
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
        Ok(Self {
            bundle,
            id,
            attachment_id: id,
        })
    }

    // INVARIANT: Re-selecting identical arms must never authorize a stale attachment.
    // Keep the content identity stable for inventory and use a distinct wire token.
    pub fn activate(mut self, revision: u64) -> Self {
        let mut digest = Sha256::new();
        digest.update(b"rua.controller.activation.v1\0");
        digest.update(revision.to_be_bytes());
        digest.update(self.id.as_bytes());
        self.attachment_id = digest_uuid(digest);
        self.bundle.configuration_id = self.attachment_id.as_bytes().to_vec();
        self
    }

    pub fn bundle(&self, manifest_only: bool) -> ControllerConfiguration {
        if !manifest_only {
            return self.bundle.clone();
        }
        ControllerConfiguration {
            arms: self
                .bundle
                .arms
                .iter()
                .map(|arm| AssignedArm {
                    name: arm.name.clone(),
                    config_json: arm.config_json.clone(),
                    usb_serial: arm.usb_serial.clone(),
                    model_digest: arm.model_digest.clone(),
                    assets: Vec::new(),
                })
                .collect(),
            configuration_id: self.bundle.configuration_id.clone(),
        }
    }

    pub fn model(&self, digest: &[u8]) -> Option<ControllerModel> {
        self.bundle
            .arms
            .iter()
            .find(|arm| arm.model_digest == digest)
            .map(|arm| ControllerModel {
                assets: arm.assets.clone(),
            })
    }
}

#[doc(hidden)]
pub fn model_digest(assets: &[ModelAsset]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"rua.controller.model.v1\0");
    for asset in assets {
        digest.update((asset.path.len() as u64).to_be_bytes());
        digest.update(asset.path.as_bytes());
        digest.update(Sha256::digest(&asset.content));
    }
    digest.finalize().into()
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
                    content: digest.finalize().to_vec().into(),
                });
            }
            Self::Transfer { .. } => self.read(path)?,
        };
        let fingerprint = fingerprint_asset(name, &content);
        bundle.push(ModelAsset {
            path: name.into(),
            content: content.into(),
        });
        Ok(fingerprint)
    }
}

fn fingerprint_asset(name: &str, content: &[u8]) -> ModelAsset {
    ModelAsset {
        path: name.into(),
        content: Sha256::digest(content).to_vec().into(),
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
            model_digest: Vec::new(),
        };
        let mut encoded = Vec::new();
        material.encode_length_delimited(&mut encoded)?;
        digest.update(encoded);
        bundle.push(arm);
    }
    Ok((bundle, digest_uuid(digest)))
}

fn digest_uuid(digest: Sha256) -> uuid::Uuid {
    let digest = digest.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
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
            content: urdf_xml.into(),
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
        model_digest: if assets.is_empty() {
            Vec::new()
        } else {
            model_digest(&assets).to_vec()
        },
        assets,
    };
    Ok((arm, fingerprints))
}
