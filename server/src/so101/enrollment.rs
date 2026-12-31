use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use hebbian_contracts::{AdapterSerial, ControllerConfigInput, So101Enrollment};
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller_cloud::assets::{mesh_paths, relative_asset};
use hebbian_rua_so101::{selection, setup::ArmSetup};
use sha2::{Digest, Sha256};

use super::{
    CONTROL_GROUP_NAME, JointLimitSource, RegisteredArmSelection, controller_config_input,
};

const SETUP_LIMIT: usize = 4096;
const CALIBRATION_LIMIT: usize = 8192;

pub(crate) const PROFILE_ASSETS: [&str; 5] = [
    "profiles/so101.toml",
    "profiles/so101-common.toml",
    "profiles/so101-description.toml",
    "profiles/so101-soft-gripper-camera-assembly.toml",
    "model/robot-assemblies.toml",
];

pub(crate) fn connected_enrollment(serial: &str) -> Result<So101Enrollment> {
    let serial = AdapterSerial::try_from(serial.to_owned()).map_err(anyhow::Error::msg)?;
    // ROBOT-SAFETY: Enumerate USB metadata only. The usual profile selection
    // also installs a local calibration, which enrollment must never do.
    let inventory = selection::discover(None)?;
    let registered = selection::select_connected(&inventory, Some(serial.as_str()))?;
    snapshot(&serial, &registered.directory)
}

pub(super) fn snapshot(serial: &AdapterSerial, directory: &Path) -> Result<So101Enrollment> {
    // ROBOT-SAFETY: Ignoring a reduced speed cap or a different supply window
    // could apply the wrong operating limits to an otherwise matching arm.
    for name in ["motion.toml", "power.toml"] {
        ensure!(
            !directory.join(name).try_exists()?,
            "SO-101 enrollment does not support {name} overrides"
        );
    }
    for (name, limit) in [
        ("setup.toml", SETUP_LIMIT),
        ("calibration.json", CALIBRATION_LIMIT),
    ] {
        let metadata = fs::symlink_metadata(directory.join(name))?;
        ensure!(
            metadata.is_file() && metadata.len() <= limit as u64,
            "Expected a regular {name} file of at most {limit} bytes"
        );
    }
    let setup = ArmSetup::load(&directory.join("setup.toml"), serial.as_str())?;
    let calibration = setup
        .motor_ids
        .load_named_calibration(&directory.join("calibration.json"))?;
    ensure!(
        !directory.join(".calibration-pending").try_exists()?,
        "SO-101 calibration is incomplete"
    );
    // WHY: Transfer only the validated fields, leaving comments, file paths
    // and unrelated registry data on the controller computer.
    Ok(So101Enrollment {
        serial: serial.clone(),
        setup_toml: toml::to_string(&setup)?,
        calibration_json: serde_json::to_string(&calibration)?,
    })
}

fn isolated_registry(arm: &So101Enrollment) -> Result<tempfile::TempDir> {
    ensure!(
        arm.setup_toml.len() <= SETUP_LIMIT && arm.calibration_json.len() <= CALIBRATION_LIMIT,
        "SO-101 registration documents exceed the enrollment limits"
    );
    // INVARIANT: An uploaded serial never selects a file in the server's
    // registry. Only the two supplied documents exist in this private root.
    let root = tempfile::tempdir()?;
    let directory = root.path().join("arms").join(arm.serial.as_str());
    fs::create_dir_all(&directory)?;
    fs::write(directory.join("setup.toml"), &arm.setup_toml)?;
    fs::write(directory.join("calibration.json"), &arm.calibration_json)?;
    ensure!(
        snapshot(&arm.serial, &directory)? == *arm,
        "Expected canonical SO-101 registration documents"
    );
    Ok(root)
}

pub(crate) fn paired_configuration(
    arm: &So101Enrollment,
    profile_directory: &Path,
) -> Result<ControllerConfigInput> {
    let registry = isolated_registry(arm)?;
    RegisteredArmSelection {
        registry_directory: Some(registry.path()),
        serial: arm.serial.as_str(),
    }
    .configuration(profile_directory)
}

pub(crate) fn validate_enrollment(arm: &So101Enrollment, profile_directory: &Path) -> Result<()> {
    let configuration = ControllerConfig::try_from(paired_configuration(arm, profile_directory)?)?;
    crate::controller_backend::hardware(&configuration)?;
    Ok(())
}

#[derive(serde::Deserialize)]
struct PinnedAssets {
    files: BTreeMap<String, String>,
}

impl PinnedAssets {
    fn verify(&self, name: &str, path: &Path) -> Result<()> {
        let expected = self.files.get(name).context("Unknown SO-101 asset")?;
        let mut digest = digest_io::IoWrapper(Sha256::new());
        std::io::copy(&mut fs::File::open(path)?, &mut digest)?;
        ensure!(
            hex::encode(digest.0.finalize()) == *expected,
            "SO-101 asset does not match this controller build"
        );
        Ok(())
    }
}

pub(crate) fn verify_local_setup(arm: &So101Enrollment) -> Result<()> {
    // INVARIANT: The driver has just resolved the enrolled serial. Read its
    // registry entry after any USB wait, without probing the adapter twice.
    let registered = selection::select_remote(None, arm.serial.as_str())?;
    ensure!(
        snapshot(&arm.serial, &registered.directory)? == *arm,
        "Local SO-101 setup changed since pairing"
    );
    Ok(())
}

pub(crate) fn verify_configuration(
    arm: &So101Enrollment,
    input: &ControllerConfigInput,
) -> Result<()> {
    // ROBOT-SAFETY: A model digest from the server checks transport integrity.
    // Only this build's trusted profiles can establish the expected limits,
    // motor mapping, geometry and guards for the locally calibrated arm.
    let pins: PinnedAssets = toml::from_str(include_str!("../../../robots/so101/assets.toml"))?;
    let urdf = Path::new(&input.urdf);
    let assets = urdf.parent().context("Missing SO-101 model directory")?;
    for name in PROFILE_ASSETS {
        pins.verify(name, &assets.join(name))?;
    }
    let registry = isolated_registry(arm)?;
    let (mut robot, calibration) = RegisteredArmSelection {
        registry_directory: Some(registry.path()),
        serial: arm.serial.as_str(),
    }
    .registered_remote_profile(&assets.join("profiles"))?;
    let model = robot
        .urdf
        .file_name()
        .and_then(|name| name.to_str())
        .context("Missing SO-101 URDF name")?;
    pins.verify(&format!("model/{model}"), urdf)?;
    for mesh in mesh_paths(&urdf_rs::read_file(urdf)?) {
        pins.verify(
            &format!("model/{mesh}"),
            &assets.join(relative_asset(mesh)?),
        )?;
    }
    urdf.clone_into(&mut robot.urdf);
    let mut expected = controller_config_input(
        &robot,
        CONTROL_GROUP_NAME,
        JointLimitSource::Calibration,
        Some(calibration.path()),
    )?;
    // WHY: The installer chooses this path. It can include OS-level symlinks
    // to a temporary directory, while the profile loader canonicalizes it.
    expected.urdf.clone_from(&input.urdf);
    ensure!(
        serde_json::to_value(input)? == serde_json::to_value(expected)?,
        "The assigned SO-101 configuration differs from the local setup"
    );
    Ok(())
}
