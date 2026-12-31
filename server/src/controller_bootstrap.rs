use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_contracts::ControllerConfigInput;
use hebbian_rua_controller_cloud::assets::{mesh_paths, model_digest, relative_asset};
use prost::Message;
use sha2::{Digest, Sha256};

use hebbian_rua_controller_cloud::wire::{
    AssignedControlGroup, ControllerConfiguration, ControllerModel, ModelAsset,
};

use hebbian_rua_controller_cloud::CONFIGURATION_LIMIT;

const ASSET_LIMIT: usize = CONFIGURATION_LIMIT - 1024 * 1024;

pub(crate) struct PublishedConfiguration {
    pub manifest: ControllerConfiguration,
    models: BTreeMap<[u8; 32], ControllerModel>,
    pub id: uuid::Uuid,
    pub attachment_id: uuid::Uuid,
}

impl PublishedConfiguration {
    pub fn load(
        mut control_groups: Vec<(String, PathBuf)>,
        usb_serials: &BTreeMap<String, String>,
        paired_so101: bool,
    ) -> anyhow::Result<Self> {
        let mut models = BTreeMap::new();
        let mut storage = AssetStorage::Transfer {
            models: &mut models,
            remaining: ASSET_LIMIT,
            paired_so101,
        };
        let (control_groups, id) =
            build_configuration(&mut control_groups, usb_serials, &mut storage)?;
        let manifest = ControllerConfiguration {
            control_groups,
            configuration_id: id.as_bytes().to_vec(),
        };
        Ok(Self {
            manifest,
            models,
            id,
            attachment_id: id,
        })
    }

    // INVARIANT: Re-selecting identical control groups must never authorize a stale attachment.
    // Keep the content identity stable for inventory and use a distinct wire token.
    pub fn activate(mut self, revision: u64) -> Self {
        let mut digest = Sha256::new();
        digest.update(b"rua.controller.activation.v1\0");
        digest.update(revision.to_be_bytes());
        digest.update(self.id.as_bytes());
        self.attachment_id = digest_uuid(digest);
        self.manifest.configuration_id = self.attachment_id.as_bytes().to_vec();
        self
    }

    pub fn model(&self, digest: &[u8]) -> Option<ControllerModel> {
        self.models.get(digest).cloned()
    }
}

#[doc(hidden)]
pub fn local_configuration_id(control_groups: &[(String, PathBuf)]) -> anyhow::Result<uuid::Uuid> {
    let mut control_groups = control_groups.to_vec();
    let (_, id) = build_configuration(
        &mut control_groups,
        &BTreeMap::new(),
        &mut AssetStorage::Local,
    )?;
    Ok(id)
}

enum AssetStorage<'a> {
    Local,
    Transfer {
        remaining: usize,
        models: &'a mut BTreeMap<[u8; 32], ControllerModel>,
        paired_so101: bool,
    },
}

impl AssetStorage<'_> {
    fn read(&mut self, path: &Path) -> anyhow::Result<Vec<u8>> {
        let mut file =
            std::fs::File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
        match self {
            Self::Local => {
                let mut content = Vec::new();
                file.read_to_end(&mut content)?;
                Ok(content)
            }
            Self::Transfer { remaining, .. } => {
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

    fn resolve_asset(&self, root: &Path, asset: &str) -> anyhow::Result<PathBuf> {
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
    ) -> anyhow::Result<[u8; 32]> {
        let content = match self {
            Self::Local => {
                let mut digest = digest_io::IoWrapper(Sha256::new());
                let mut file = std::fs::File::open(path)
                    .with_context(|| format!("Cannot open {}", path.display()))?;
                std::io::copy(&mut file, &mut digest)?;
                return Ok(digest.0.finalize().into());
            }
            Self::Transfer { .. } => self.read(path)?,
        };
        let fingerprint = Sha256::digest(&content).into();
        bundle.push(ModelAsset {
            path: name.into(),
            content: content.into(),
        });
        Ok(fingerprint)
    }
}

fn build_configuration(
    control_groups: &mut [(String, PathBuf)],
    usb_serials: &BTreeMap<String, String>,
    storage: &mut AssetStorage<'_>,
) -> anyhow::Result<(Vec<AssignedControlGroup>, uuid::Uuid)> {
    control_groups.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let mut digest = Sha256::new();
    digest.update(b"rua.controller.configuration.v2\0");
    let mut bundle = Vec::new();
    for (name, path) in control_groups {
        let control_group =
            build_control_group(name, path, usb_serials.get(name).cloned(), storage).with_context(
                || format!("Cannot prepare configuration for control group {name}"),
            )?;
        digest.update(control_group.encode_length_delimited_to_vec());
        bundle.push(control_group);
    }
    Ok((bundle, digest_uuid(digest)))
}

fn digest_uuid(digest: Sha256) -> uuid::Uuid {
    let digest = digest.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

fn build_control_group(
    name: &str,
    config_path: &Path,
    usb_serial: Option<String>,
    storage: &mut AssetStorage<'_>,
) -> anyhow::Result<AssignedControlGroup> {
    let mut config: ControllerConfigInput = serde_json::from_slice(&storage.read(config_path)?)?;
    let urdf = Path::new(&config.urdf);
    let model_root = urdf
        .canonicalize()?
        .parent()
        .context("URDF has no model directory")?
        .to_path_buf();
    let urdf_xml = storage.read(urdf)?;
    let model = urdf_rs::read_from_string(std::str::from_utf8(&urdf_xml)?)?;
    let mut fingerprints = vec![("model.urdf", Sha256::digest(&urdf_xml).into())];
    let mut assets = Vec::new();
    if matches!(storage, AssetStorage::Transfer { .. }) {
        assets.push(ModelAsset {
            path: "model.urdf".into(),
            content: urdf_xml.into(),
        });
    }
    for asset in mesh_paths(&model) {
        let path = storage.resolve_asset(&model_root, asset)?;
        fingerprints.push((asset, storage.collect(asset, &path, &mut assets)?));
    }
    if matches!(
        storage,
        AssetStorage::Transfer {
            paired_so101: true,
            ..
        }
    ) {
        // ROBOT-SAFETY: The companion verifies these against its built-in pins
        // and rebuilds the expected settings from the local calibration.
        let catalog = model_root.parent().context("Missing SO-101 catalog")?;
        for asset in crate::so101::PROFILE_ASSETS {
            let path = storage.resolve_asset(catalog, asset)?;
            fingerprints.push((asset, storage.collect(asset, &path, &mut assets)?));
        }
    }
    config.urdf = "model.urdf".into();
    if let Some(policy) = &mut config.policy {
        fingerprints.push((
            "policy.onnx",
            storage.collect("policy.onnx", Path::new(&policy.onnx), &mut assets)?,
        ));
        policy.onnx = "policy.onnx".into();
    }
    config.trace_directory = hebbian_rua_controller::config::default_trace_directory();
    let digest = model_digest(fingerprints);
    if let AssetStorage::Transfer { models, .. } = storage {
        models.entry(digest).or_insert(ControllerModel { assets });
    }
    Ok(AssignedControlGroup {
        name: name.into(),
        config_json: serde_json::to_vec(&config)?,
        usb_serial,
        model_digest: digest.to_vec(),
    })
}
