mod management;
mod store;

pub(crate) use store::ConfigurationDenial;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_contracts::CameraName;
use hebbian_rua_controller::config::{BasePose, SimPlantConfig};
use hebbian_rua_controller::control_loop::validate_group_frequency;
use hebbian_rua_server::controller_pairing::PairingIssuer;
use hebbian_rua_server::controller_process::PlantSelection;
use hebbian_rua_server::controller_supervisor::RemoteControllerListener;
use hebbian_rua_server::profile::{self, JointLimitSource, RobotProfile};
use hebbian_rua_server::recording::SharedRecordingNotice;
use hebbian_rua_server::web::{MediaCapabilities, SharedCameraRole, SharedCameraRoom, WebSettings};
use serde::Deserialize;
use server_access::new_room_name;
use sha2::{Digest, Sha256};

use crate::commands::ServeArguments;
use crate::controller_setup::{ConfiguredArm, DEFAULT_STAND_IN_LAG_SECONDS};
use crate::media::{MediaPlan, SIMULATOR_CAMERA_SOCKET};
use crate::run::{ApiDeployment, ControllerDeployment, ControllerGroup};
use crate::so101::SelectionArguments;

use super::{
    WorkDirectory, apply_camera_overrides, clear_simulator_arms, publish_simulator_arms,
    write_arm_config,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerConfiguration {
    arms: BTreeMap<String, ArmConfiguration>,
    controllers: BTreeMap<String, GroupConfiguration>,
    media_room_namespace: Option<uuid::Uuid>,
    #[serde(default)]
    shared_cameras: BTreeMap<CameraName, SharedCameraConfiguration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedCameraConfiguration {
    publisher_group: String,
    viewer_groups: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArmConfiguration {
    #[serde(default)]
    profile: String,
    #[serde(default)]
    profile_arm: String,
    so101_serial: Option<String>,
    calibration_directory: Option<PathBuf>,
    base_pose: Option<BasePose>,
    policy_onnx: Option<PathBuf>,
    mirror_so101_serial: Option<String>,
    so101_config_directory: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupConfiguration {
    arms: Vec<String>,
    deployment: DeploymentConfiguration,
    // INVARIANT: Defaults to the controller name. Keep it stable to keep the robot's stored data.
    storage_id: Option<String>,
    // CONSTRAINT: Required when the server runs more than one controller.
    media_address: Option<SocketAddr>,
    #[serde(default)]
    camera_publish_issuer: hebbian_rua_server::web::CameraPublishIssuerPolicy,
    #[serde(default)]
    cameras: BTreeMap<String, String>,
    #[serde(default)]
    usb_cameras: BTreeMap<String, String>,
}

impl GroupConfiguration {
    fn storage_id<'a>(&'a self, name: &'a str) -> &'a str {
        self.storage_id.as_deref().unwrap_or(name)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "mode", deny_unknown_fields)]
enum DeploymentConfiguration {
    Hardware,
    Simulator,
    StandIn,
    Remote {
        address: SocketAddr,
        credential_env: String,
        #[serde(default)]
        usb_serials: BTreeMap<String, String>,
        tls_certificate: PathBuf,
        tls_key: PathBuf,
        pairing_code_file: Option<PathBuf>,
        pairing_issuer_credential_env: Option<String>,
    },
}

impl DeploymentConfiguration {
    fn build(
        self,
        config_directory: &Path,
        work_directory: &Path,
    ) -> anyhow::Result<ControllerDeployment> {
        let plant = match self {
            Self::Hardware => PlantSelection::ConfiguredHardware,
            Self::Simulator => PlantSelection::Simulator {
                socket_directory: work_directory.to_path_buf(),
            },
            Self::StandIn => PlantSelection::NoPhysicsStandIn {
                lag_seconds: DEFAULT_STAND_IN_LAG_SECONDS,
            },
            Self::Remote {
                address,
                credential_env,
                usb_serials,
                tls_certificate,
                tls_key,
                pairing_code_file,
                pairing_issuer_credential_env,
            } => {
                let credential = std::env::var(&credential_env)
                    .with_context(|| format!("Missing controller credential in {credential_env}"))?
                    .parse::<uuid::Uuid>()
                    .context("The provisioned controller credential must be a UUID")?;
                ensure!(
                    credential.get_version() == Some(uuid::Version::Random),
                    "The controller credential must be a randomly generated UUID"
                );
                let pairing_issuer = pairing_issuer_credential_env
                    .map(|variable| {
                        let code_file = pairing_code_file.clone()
                            .context("A pairing issuer requires pairing_code_file")?;
                        let issuer_credential = std::env::var(&variable)
                            .with_context(|| format!("Missing pairing issuer credential in {variable}"))?
                            .parse::<uuid::Uuid>()
                            .context("The pairing issuer credential must be a UUID")?;
                        ensure!(
                            issuer_credential.get_version() == Some(uuid::Version::Random)
                                && issuer_credential != credential,
                            "The pairing issuer credential must be a distinct, randomly generated UUID"
                        );
                        Ok(PairingIssuer::new(code_file, issuer_credential))
                    })
                    .transpose()?;
                return Ok(ControllerDeployment::Remote(Box::new(
                    RemoteControllerListener {
                        activation: None,
                        address,
                        credential,
                        usb_serials,
                        pairing_code_file,
                        pairing_issuer,
                        trace_directories: BTreeMap::new(),
                        trace_archive: None,
                        reported_board: std::sync::Arc::new(tokio::sync::watch::Sender::new(None)),
                        identity: tonic::transport::Identity::from_pem(
                            std::fs::read(config_directory.join(tls_certificate))?,
                            std::fs::read(config_directory.join(tls_key))?,
                        ),
                    },
                )));
            }
        };
        Ok(ControllerDeployment::Local(plant))
    }
}

impl ServerConfiguration {
    fn discovered(profile: &RobotProfile) -> Self {
        Self {
            arms: profile
                .arms
                .iter()
                .map(|arm| {
                    (
                        arm.clone(),
                        ArmConfiguration {
                            profile: "auto".into(),
                            profile_arm: arm.clone(),
                            so101_serial: None,
                            calibration_directory: None,
                            base_pose: None,
                            policy_onnx: None,
                            mirror_so101_serial: None,
                            so101_config_directory: None,
                        },
                    )
                })
                .collect(),
            controllers: BTreeMap::from([(
                "main".into(),
                GroupConfiguration {
                    arms: profile.arms.clone(),
                    deployment: DeploymentConfiguration::Hardware,
                    storage_id: None,
                    media_address: None,
                    camera_publish_issuer:
                        hebbian_rua_server::web::CameraPublishIssuerPolicy::default(),
                    cameras: profile.cameras.clone(),
                    usb_cameras: profile.usb_cameras.clone(),
                },
            )]),
            media_room_namespace: None,
            shared_cameras: BTreeMap::new(),
        }
    }

    fn assign_registered_serials(&mut self) -> anyhow::Result<()> {
        for (name, group) in &mut self.controllers {
            for arm_name in &group.arms {
                let Some(arm) = self.arms.get(arm_name) else {
                    continue;
                };
                let Some(serial) = &arm.so101_serial else {
                    continue;
                };
                ensure!(
                    arm.profile.is_empty()
                        && arm.profile_arm.is_empty()
                        && arm.mirror_so101_serial.is_none()
                        && arm.calibration_directory.is_none(),
                    "Arm {arm_name}: use so101_serial by itself to select the registered profile"
                );
                if matches!(group.deployment, DeploymentConfiguration::Hardware) {
                    continue;
                }
                let DeploymentConfiguration::Remote { usb_serials, .. } = &mut group.deployment
                else {
                    anyhow::bail!(
                        "Arm {arm_name} needs a hardware or remote controller to use so101_serial"
                    );
                };
                match usb_serials.entry(arm_name.clone()) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(serial.clone());
                    }
                    std::collections::btree_map::Entry::Occupied(entry) => {
                        ensure!(
                            entry.get() == serial,
                            "Controller {name} assigns a different serial to arm {arm_name}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn resolve_pairing_files(&mut self, config_directory: &Path) -> anyhow::Result<()> {
        let mut locations = BTreeSet::new();
        let mut existing_files = BTreeSet::new();
        for (controller, group) in &mut self.controllers {
            let DeploymentConfiguration::Remote {
                pairing_code_file: Some(path),
                ..
            } = &mut group.deployment
            else {
                continue;
            };
            let declared = config_directory.join(&*path);
            let (location, identity) = pairing_file_location(&declared)
                .with_context(|| format!("Controller {controller} pairing code file"))?;
            ensure!(
                locations.insert(location.clone())
                    && identity.is_none_or(|identity| existing_files.insert(identity)),
                "Controller {controller} must have its own pairing code file"
            );
            *path = location;
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        config_directory: &Path,
        arguments: &mut ServeArguments,
        web: &WebSettings,
        purpose: Purpose,
    ) -> anyhow::Result<()> {
        self.assign_registered_serials()?;
        self.validate_assignments(config_directory)?;
        self.resolve_pairing_files(config_directory)?;
        self.apply_command_line_cameras(arguments)?;
        self.validate_robots(web, purpose)
    }

    // CONSTRAINT: `--camera` names a camera on the only robot; it cannot choose between robots.
    fn apply_command_line_cameras(&mut self, arguments: &mut ServeArguments) -> anyhow::Result<()> {
        if arguments.cameras.is_empty() {
            return Ok(());
        }
        let mut controllers = self.controllers.values_mut();
        let (Some(controller), None) = (controllers.next(), controllers.next()) else {
            anyhow::bail!("--camera needs exactly one controller. Configure cameras per controller")
        };
        apply_camera_overrides(
            &mut controller.cameras,
            &mut controller.usb_cameras,
            std::mem::take(&mut arguments.cameras),
        );
        Ok(())
    }

    fn validate_robots(&self, web: &WebSettings, purpose: Purpose) -> anyhow::Result<()> {
        ensure!(
            self.shared_cameras.is_empty() || !web.local_cameras_only,
            "Shared cameras require LiveKit"
        );
        validate_group_storage_ids(&self.controllers)?;
        for (camera, sharing) in &self.shared_cameras {
            ensure!(
                self.controllers.contains_key(&sharing.publisher_group)
                    && sharing
                        .viewer_groups
                        .iter()
                        .all(|group| self.controllers.contains_key(group)),
                "Shared camera {} refers to an unknown controller",
                camera.as_str()
            );
            for group in &sharing.viewer_groups {
                if group != &sharing.publisher_group {
                    let media = &self.controllers[group];
                    ensure!(
                        !media.cameras.contains_key(camera.as_str())
                            && !media.usb_cameras.contains_key(camera.as_str()),
                        "Controller {group} already has a camera named {}",
                        camera.as_str()
                    );
                }
            }
        }
        let multiple = self.controllers.len() > 1;
        ensure!(
            !multiple || web.room.is_none(),
            "Each controller gets its own LiveKit room. Remove --room to serve several controllers"
        );
        let mut ports = BTreeSet::new();
        let mut remote_credentials = BTreeSet::new();
        let mut credential_names = BTreeSet::new();
        for (name, controller) in &self.controllers {
            if multiple {
                let media_address = controller.media_address.with_context(|| {
                    format!("Controller {name} needs a media_address when the server runs several controllers")
                })?;
                ensure!(
                    media_address.ip().is_loopback()
                        && media_address.port() != 0
                        && ports.insert(media_address.port()),
                    "Controller {name} needs a unique loopback media port"
                );
            }
            if let DeploymentConfiguration::Remote { credential_env, .. } = &controller.deployment {
                ensure!(
                    credential_names.insert(credential_env),
                    "Controller group {name} must use a distinct credential variable"
                );
                if purpose == Purpose::Inspect {
                    continue;
                }
                let credential = std::env::var(credential_env).with_context(|| {
                    format!("Read controller credential environment variable {credential_env}")
                })?;
                ensure!(
                    remote_credentials.insert(uuid::Uuid::parse_str(&credential)?),
                    "Controller group {name} must use a distinct credential"
                );
            }
        }
        Ok(())
    }

    fn validate_assignments(&self, config_directory: &Path) -> anyhow::Result<()> {
        profile::validate_arm_names(self.arms.keys().map(String::as_str))?;
        profile::validate_arm_names(self.controllers.keys().map(String::as_str))?;
        let mut assigned = BTreeSet::new();
        let mut registered_serials = BTreeMap::new();
        let mut local_adapters = BTreeSet::new();
        let mut endpoints = BTreeSet::new();
        for (controller, group) in &self.controllers {
            ensure!(
                !group.arms.is_empty(),
                "Controller {controller} has no arms"
            );
            if let DeploymentConfiguration::Remote {
                address,
                usb_serials,
                ..
            } = &group.deployment
            {
                ensure!(
                    address.port() == 0 || endpoints.insert(*address),
                    "Controller {controller} has a duplicate listener address"
                );
                for arm in usb_serials.keys() {
                    ensure!(
                        group.arms.contains(arm),
                        "Controller {controller} assigns a USB serial to unknown arm {arm}"
                    );
                }
            }
            let mut group_adapters = BTreeSet::new();
            for arm in &group.arms {
                ensure!(
                    self.arms.contains_key(arm),
                    "Controller {controller} names unknown arm {arm}"
                );
                ensure!(assigned.insert(arm), "Arm {arm} is assigned more than once");
                let serial = match &group.deployment {
                    DeploymentConfiguration::Remote { usb_serials, .. } => usb_serials.get(arm),
                    _ => self.arms[arm].so101_serial.as_ref(),
                };
                if let Some(serial) = serial {
                    let identity = hebbian_rua_so101::discovery::ControllerSerial::parse(serial)?;
                    ensure!(
                        group_adapters.insert(identity.clone()),
                        "Controller {controller} assigns the same USB serial twice"
                    );
                    if matches!(group.deployment, DeploymentConfiguration::Hardware) {
                        ensure!(
                            local_adapters.insert(identity.clone()),
                            "Arm {arm} reuses a local adapter"
                        );
                    }
                    // WHY: Independent registries can contain adapters with the same serial.
                    // Resolve aliases before checking exclusive ownership inside one registry.
                    let registry = self.arms[arm].so101_config_directory.as_ref().map_or_else(
                        hebbian_rua_so101::setup::default_arm_config_directory,
                        |relative| Ok(config_directory.join(relative)),
                    )?;
                    let registry = registry.canonicalize().unwrap_or(registry);
                    if let Some(previous) = registered_serials.insert((registry, identity), arm) {
                        anyhow::bail!("Arms {previous} and {arm} use the same registered adapter");
                    }
                }
            }
        }
        for name in self.arms.keys() {
            ensure!(assigned.contains(name), "Arm {name} needs a controller");
        }
        Ok(())
    }
}

type FileIdentity = (u64, u64);

fn pairing_file_location(path: &Path) -> anyhow::Result<(PathBuf, Option<FileIdentity>)> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {
            let location = path.canonicalize()?;
            let metadata = location.metadata()?;
            ensure!(
                metadata.is_file(),
                "Pairing code path must be a regular file"
            );
            Ok((location, Some((metadata.dev(), metadata.ino()))))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .context("Pairing code file has no parent directory")?;
            let name = path
                .file_name()
                .context("Pairing code path needs a filename")?;
            Ok((parent.canonicalize()?.join(name), None))
        }
        Err(error) => Err(error.into()),
    }
}

struct ArmProfiles<'a> {
    config_directory: &'a Path,
    profile_directory: &'a Path,
    discovered: Option<&'a RobotProfile>,
}

impl ArmProfiles<'_> {
    fn load<'a>(
        &'a self,
        arm: &ArmConfiguration,
    ) -> anyhow::Result<std::borrow::Cow<'a, RobotProfile>> {
        if arm.profile == "auto" {
            return self
                .discovered
                .map(std::borrow::Cow::Borrowed)
                .context("An explicit server config needs a named robot profile for each arm");
        }
        let reference = Path::new(&arm.profile);
        let profile_name = if reference.extension().is_some_and(|ext| ext == "toml")
            || reference.components().count() > 1
        {
            self.config_directory
                .join(reference)
                .to_string_lossy()
                .into_owned()
        } else {
            arm.profile.clone()
        };
        let policy_onnx = arm
            .policy_onnx
            .as_ref()
            .map(|path| self.config_directory.join(path));
        SelectionArguments::default()
            .load_profile(
                &profile_name,
                self.profile_directory,
                false,
                policy_onnx.as_deref(),
            )
            .map(std::borrow::Cow::Owned)
    }
}

fn resolve_arm_profile<'a>(
    arm: &'a ArmConfiguration,
    profiles: &'a ArmProfiles<'_>,
    registry_calibration: &Path,
) -> anyhow::Result<(std::borrow::Cow<'a, RobotProfile>, &'a str, PathBuf)> {
    let explicit_calibration = arm
        .calibration_directory
        .as_ref()
        .map(|path| profiles.config_directory.join(path));
    let local_calibration = explicit_calibration
        .unwrap_or_else(hebbian_rua_so101::calibration::lerobot_calibration_root);
    if let Some(serial) = &arm.so101_serial {
        let selection = SelectionArguments {
            so101_serial: Some(serial.clone()),
            so101_config_directory: arm
                .so101_config_directory
                .as_ref()
                .map(|path| profiles.config_directory.join(path)),
        };
        let policy = arm
            .policy_onnx
            .as_ref()
            .map(|path| profiles.config_directory.join(path));
        let robot = selection.registered_remote_profile(
            profiles.profile_directory,
            registry_calibration,
            policy.as_deref(),
        )?;
        return Ok((
            std::borrow::Cow::Owned(robot),
            "arm",
            registry_calibration.to_path_buf(),
        ));
    }
    Ok((
        profiles.load(arm)?,
        arm.profile_arm.as_str(),
        local_calibration,
    ))
}

// WHY: What drives an arm's joints decides its joint limits and backend.
#[derive(Clone)]
enum ArmPlant {
    Hardware,
    Remote,
    Simulator(SimPlantConfig),
    StandIn,
}

impl ArmPlant {
    fn of(deployment: &DeploymentConfiguration, arguments: &ServeArguments) -> Self {
        match deployment {
            DeploymentConfiguration::Hardware => Self::Hardware,
            DeploymentConfiguration::Remote { .. } => Self::Remote,
            DeploymentConfiguration::StandIn => Self::StandIn,
            DeploymentConfiguration::Simulator => Self::Simulator(SimPlantConfig {
                connect_timeout_seconds: arguments.simulator_connect_seconds,
                reply_timeout_seconds: arguments.simulator_reply_seconds,
                real_time: true,
            }),
        }
    }
}

// WHY: An arm named only by its adapter serial is built from the arm registry,
// so installing a different physical arm needs no server.json entry.
pub(super) struct RegisteredArms {
    config_directory: PathBuf,
    profile_directory: PathBuf,
    trace_directory: PathBuf,
    // WHY: None uses the server's configured SO-101 registry checkout.
    registry_directory: Option<PathBuf>,
    plant: ArmPlant,
}

impl RegisteredArms {
    pub(super) fn build(
        &self,
        name: &str,
        serial: &hebbian_contracts::AdapterSerial,
        base_pose: Option<BasePose>,
        work_directory: &Path,
    ) -> anyhow::Result<ConfiguredArm> {
        let arm = ArmConfiguration {
            profile: String::new(),
            profile_arm: String::new(),
            so101_serial: Some(serial.to_string()),
            calibration_directory: None,
            base_pose,
            policy_onnx: None,
            mirror_so101_serial: None,
            so101_config_directory: self.registry_directory.clone(),
        };
        let profiles = ArmProfiles {
            config_directory: &self.config_directory,
            profile_directory: &self.profile_directory,
            discovered: None,
        };
        configured_arm(
            name,
            &arm,
            &self.plant,
            &profiles,
            work_directory,
            &self.trace_directory,
        )
        .with_context(|| format!("Registered arm {serial}"))
    }
}

fn configured_arm(
    name: &str,
    arm: &ArmConfiguration,
    plant: &ArmPlant,
    profiles: &ArmProfiles<'_>,
    work_directory: &Path,
    trace_directory: &Path,
) -> anyhow::Result<ConfiguredArm> {
    let registry_calibration = work_directory.join("registered-calibration").join(name);
    let (robot, profile_arm, calibration_root) =
        resolve_arm_profile(arm, profiles, &registry_calibration)?;
    let joint_limits = match plant {
        ArmPlant::Hardware | ArmPlant::Remote => JointLimitSource::Calibration,
        ArmPlant::Simulator(_) | ArmPlant::StandIn => JointLimitSource::Urdf,
    };
    ensure!(
        arm.calibration_directory.is_none()
            || (arm.so101_serial.is_none()
                && joint_limits == JointLimitSource::Calibration
                && robot.feetech().is_some()),
        "Arm {name}: calibration_directory requires a hardware or remote Feetech profile",
    );
    let mut input =
        profile::controller_config_input(&robot, profile_arm, joint_limits, &calibration_root)?;
    if arm.so101_serial.is_none()
        && (arm.mirror_so101_serial.is_some() || arm.so101_config_directory.is_some())
    {
        ensure!(
            matches!(plant, ArmPlant::Simulator(_) | ArmPlant::StandIn),
            "Only simulator and stand-in arms can mirror SO-101 calibration"
        );
        let selection = SelectionArguments {
            so101_config_directory: arm
                .so101_config_directory
                .as_ref()
                .map(|path| profiles.config_directory.join(path)),
            so101_serial: arm.mirror_so101_serial.clone(),
        };
        if let Some(limits) = selection.mirrored_arm_joint_limits(
            &robot,
            profiles.profile_directory,
            &work_directory.join("calibration"),
        )? {
            input.lower_limits = limits.iter().map(|(lower, _)| *lower).collect();
            input.upper_limits = limits.iter().map(|(_, upper)| *upper).collect();
        }
    }
    let uses_local_hardware = matches!(plant, ArmPlant::Hardware);
    if uses_local_hardware {
        if let Some(serial) = &arm.so101_serial {
            // WHY: Resolve only after this arm is selected and its controller process starts.
            hebbian_rua_so101::config::resolve_port(&mut input, |_| {
                crate::controller_setup::assigned_usb_reference(serial)
            })?;
        }
        ensure!(
            input.backend.is_some(),
            "A hardware group needs a hardware backend in each arm profile"
        );
    }
    if let ArmPlant::Simulator(simulator) = plant {
        input.sim_plant = Some(simulator.clone());
    }
    if let Some(base_pose) = arm.base_pose {
        ensure!(
            base_pose
                .position_meters
                .iter()
                .all(|coordinate| coordinate.is_finite())
                && base_pose.yaw_radians.is_finite(),
            "Arm {name} needs a finite base pose"
        );
        input.base_pose = Some(base_pose);
    }
    input.trace_directory = trace_directory.to_string_lossy().into_owned();
    let mut configured = write_arm_config(name, work_directory, input, uses_local_hardware)?;
    configured.adapter_serial = arm
        .so101_serial
        .clone()
        .map(hebbian_contracts::AdapterSerial::try_from)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    Ok(configured)
}

fn read_server_configuration(path: &Path) -> anyhow::Result<(ServerConfiguration, PathBuf)> {
    let path =
        std::fs::canonicalize(path).with_context(|| format!("Cannot open {}", path.display()))?;
    let document: serde_json::Value = crate::tools::read_json(&path)?;
    reject_superseded_layout(&document)
        .with_context(|| format!("Update {} for this server version", path.display()))?;
    let configuration = serde_json::from_value(document)
        .with_context(|| format!("Cannot parse {}", path.display()))?;
    let directory = path
        .parent()
        .context("Server config has no parent directory")?
        .to_owned();
    Ok((configuration, directory))
}

// WHY: Name the change for configuration keys this version no longer reads, rather
// than reporting a generic unknown field.
fn reject_superseded_layout(document: &serde_json::Value) -> anyhow::Result<()> {
    if document.get("api_groups").is_some() {
        anyhow::bail!(
            "api_groups was removed. Every controller is now its own robot: move each entry's \
             storage_id, media_address, camera_publish_issuer, cameras and usb_cameras into \
             the matching controllers entry"
        );
    }
    for key in ["cameras", "usb_cameras"] {
        if document.get(key).is_some() {
            anyhow::bail!("Move the top-level {key} into the controllers entry that owns them");
        }
    }
    Ok(())
}

fn isolated_directory(root: &Path, group: &str) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    let path = root.canonicalize()?.join(group);
    match std::fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("Create {}", path.display())),
    }
    ensure!(
        path.symlink_metadata()?.file_type().is_dir(),
        "API group storage must be a directory: {}",
        path.display()
    );
    Ok(path)
}

fn prepare_simulator<'a>(
    directory: &Path,
    groups: impl Iterator<Item = &'a ControllerGroup>,
) -> anyhow::Result<bool> {
    let simulator_arms: Vec<_> = groups
        .filter(|group| group.runs_simulator())
        .flat_map(|group| group.arms.iter())
        .collect();
    if !simulator_arms.is_empty() {
        publish_simulator_arms(directory, simulator_arms.iter().copied())?;
    }
    Ok(!simulator_arms.is_empty())
}

#[derive(Clone, Copy)]
enum MediaRoomKind {
    Controller,
    SharedCamera,
}

pub(super) fn camera_room(namespace: Option<uuid::Uuid>, camera: &str) -> String {
    grouped_media_room(namespace, MediaRoomKind::SharedCamera, camera)
}

fn grouped_media_room(
    namespace: Option<uuid::Uuid>,
    room_kind: MediaRoomKind,
    name: &str,
) -> String {
    let Some(namespace) = namespace else {
        return new_room_name();
    };
    let mut digest = Sha256::new();
    digest.update(namespace.as_bytes());
    digest.update([match room_kind {
        MediaRoomKind::Controller => b'c',
        MediaRoomKind::SharedCamera => b's',
    }]);
    digest.update(name);
    format!("rua-{}", hex::encode(digest.finalize()))
}

fn validate_group_storage_ids(
    controllers: &BTreeMap<String, GroupConfiguration>,
) -> anyhow::Result<()> {
    let mut storage_ids = BTreeSet::new();
    for (name, controller) in controllers {
        let storage_id = controller.storage_id(name);
        profile::validate_arm_names([storage_id]).context("Invalid controller storage ID")?;
        ensure!(
            storage_ids.insert(storage_id.to_ascii_lowercase()),
            "Controller storage IDs must be distinct regardless of case: {storage_id:?}"
        );
    }
    Ok(())
}

// INVARIANT: These storage paths predate the one-robot-per-API model and must not
// change, or hosted robots lose their data.
struct RobotStorageRoots {
    recordings: PathBuf,
    default_traces: PathBuf,
}

impl RobotStorageRoots {
    fn new(recordings_directory: &Path) -> Self {
        let root = recordings_directory.join("api-groups");
        Self {
            recordings: root.join("recordings"),
            default_traces: root.join("traces"),
        }
    }
}

// WHY: Before every controller became its own robot, a single-controller
// server kept recordings and job history directly in the recordings directory.
// Move that data into the robot's storage once, so it stays visible.
fn adopt_unscoped_recordings(recordings_directory: &Path, storage_id: &str) -> anyhow::Result<()> {
    let scoped_root = recordings_directory.join("api-groups");
    if scoped_root.exists() || !recordings_directory.is_dir() {
        return Ok(());
    }
    // INVARIANT: The robot storage appears only once every file is inside it. An
    // interrupted move resumes from the staging directory on the next start.
    let staging_name = ".api-groups-adopting";
    let staging_root = recordings_directory.join(staging_name);
    let entries = std::fs::read_dir(recordings_directory)?
        .filter(|entry| {
            entry
                .as_ref()
                .map_or(true, |entry| entry.file_name() != staging_name)
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    if entries.is_empty() && !staging_root.exists() {
        return Ok(());
    }
    let target = RobotStorageRoots::new(&staging_root)
        .recordings
        .join(storage_id);
    std::fs::create_dir_all(&target)?;
    for entry in entries {
        let destination = target.join(entry.file_name());
        std::fs::rename(entry.path(), &destination).with_context(|| {
            format!(
                "Move {} into {}",
                entry.path().display(),
                destination.display()
            )
        })?;
    }
    std::fs::rename(staging_root.join("api-groups"), &scoped_root)?;
    std::fs::remove_dir(&staging_root)?;
    tracing::info!(target = %scoped_root.display(), "Moved unscoped recordings into the robot's storage");
    Ok(())
}

fn robot_deployments(
    groups: Vec<(ControllerGroup, RobotMedia)>,
    configuration: &mut ServerConfiguration,
    web: &WebSettings,
    simulator_camera_socket: Option<&Path>,
) -> anyhow::Result<Vec<ApiDeployment>> {
    let media_room_namespace = configuration.media_room_namespace;
    let recordings_root = RobotStorageRoots::new(&web.recordings_directory).recordings;
    let camera_rooms: Vec<_> = std::mem::take(&mut configuration.shared_cameras)
        .into_iter()
        .map(|(camera, configuration)| {
            let room = grouped_media_room(
                media_room_namespace,
                MediaRoomKind::SharedCamera,
                camera.as_str(),
            );
            (
                camera,
                configuration,
                room,
                SharedRecordingNotice::default(),
            )
        })
        .collect();
    let simulator_groups = groups
        .iter()
        .filter(|(group, _)| group.runs_simulator())
        .count();
    groups
        .into_iter()
        .map(|(group, media_config)| {
            let name = group.name.clone();
            let room = match &web.room {
                Some(room) => room.clone(),
                None => grouped_media_room(media_room_namespace, MediaRoomKind::Controller, &name),
            };
            let shared_cameras: BTreeMap<_, _> = camera_rooms
                .iter()
                .filter_map(|(camera, configuration, room, recording_notice)| {
                    // WHY: A declared publisher has always watched its own feed.
                    let publishes = configuration.publisher_group == name;
                    let watches = publishes || configuration.viewer_groups.contains(&name);
                    SharedCameraRole::new(publishes, watches).map(|role| {
                        (
                            camera.clone(),
                            SharedCameraRoom {
                                room: room.clone(),
                                role,
                                recording_notice: recording_notice.clone(),
                            },
                        )
                    })
                })
                .collect();
            let group_web = WebSettings {
                camera_publish_issuer: media_config.camera_publish_issuer,
                room: Some(room.clone()),
                shared_cameras: shared_cameras.clone(),
                media_address: Some(media_config.media_address),
                recordings_directory: isolated_directory(
                    &recordings_root,
                    &media_config.storage_id,
                )?,
                media_status: hebbian_rua_server::media_status::MediaStatus::default(),
                ..web.clone()
            };
            // CONSTRAINT: The simulator publishes frames to one socket in the work directory.
            // Only a sole simulator robot can own it.
            let simulator_camera_socket = simulator_camera_socket
                .filter(|_| simulator_groups == 1 && group.runs_simulator())
                .map(Path::to_path_buf);
            let media = MediaPlan {
                executable: web.media_executable.clone(),
                address: media_config.media_address,
                room,
                shared_cameras,
                cameras: media_config.cameras,
                usb_cameras: media_config.usb_cameras,
                simulator_camera_socket,
            };
            Ok(ApiDeployment {
                composition: None,
                activation_directory: None,
                storage_id: media_config.storage_id,
                group,
                web: group_web,
                media,
            })
        })
        .collect()
}

fn validate_controller_arms(name: &str, arms: &[ConfiguredArm]) -> anyhow::Result<()> {
    for arm in arms {
        ensure!(
            arms.len() == 1
                || (arm.config.base_pose.is_some() && arm.config.self_collision.is_some()),
            "Controller {name}, arm {}: a multi-arm controller needs a base pose and collision model for each arm",
            arm.name.as_str()
        );
    }
    validate_group_frequency(arms.iter().map(|arm| (arm.name.as_str(), &arm.config)))
        .with_context(|| format!("Controller {name}"))?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Inspect,
    Serve,
}

struct PreparedGroup {
    name: String,
    arms: Vec<ConfiguredArm>,
    // INVARIANT: Only hardware and remote controllers drive registered arms.
    registered: Option<RegisteredArms>,
    deployment: DeploymentConfiguration,
    media: RobotMedia,
}

struct RobotMedia {
    storage_id: String,
    media_address: SocketAddr,
    camera_publish_issuer: hebbian_rua_server::web::CameraPublishIssuerPolicy,
    cameras: BTreeMap<String, String>,
    usb_cameras: BTreeMap<String, String>,
}

impl RobotMedia {
    fn resolve(name: &str, group: &GroupConfiguration, default_address: SocketAddr) -> Self {
        Self {
            storage_id: group.storage_id(name).to_owned(),
            media_address: group.media_address.unwrap_or(default_address),
            camera_publish_issuer: group.camera_publish_issuer,
            cameras: group.cameras.clone(),
            usb_cameras: group.usb_cameras.clone(),
        }
    }
}

fn prepare_groups(
    configuration: &mut ServerConfiguration,
    arguments: &ServeArguments,
    config_directory: &Path,
    discovered: Option<&RobotProfile>,
    web: &WebSettings,
    directory: &Path,
) -> anyhow::Result<Vec<PreparedGroup>> {
    if configuration.controllers.is_empty() {
        return Ok(Vec::new());
    }
    let profile_directory = arguments
        .profile_directory
        .clone()
        .map_or_else(profile::default_profile_directory, Ok)?;
    let profiles = ArmProfiles {
        config_directory,
        profile_directory: &profile_directory,
        discovered,
    };
    let default_trace_root = RobotStorageRoots::new(&web.recordings_directory).default_traces;
    let trace_root = arguments
        .trace_directory
        .as_deref()
        .unwrap_or(&default_trace_root);
    let mut groups = Vec::new();
    for (name, group) in std::mem::take(&mut configuration.controllers) {
        // CONSTRAINT: Trace directories are keyed by controller name, not storage ID.
        let trace_directory = isolated_directory(trace_root, &name)?;
        let mut arms = Vec::with_capacity(group.arms.len());
        for arm_name in &group.arms {
            let arm = configuration
                .arms
                .get(arm_name)
                .context("Missing validated arm")?;
            arms.push(
                configured_arm(
                    arm_name,
                    arm,
                    &ArmPlant::of(&group.deployment, arguments),
                    &profiles,
                    directory,
                    &trace_directory,
                )
                .with_context(|| format!("Controller {name}, arm {arm_name}"))?,
            );
        }
        validate_controller_arms(&name, &arms)?;
        let media = RobotMedia::resolve(&name, &group, arguments.media_address);
        let plant = ArmPlant::of(&group.deployment, arguments);
        let registered =
            matches!(plant, ArmPlant::Hardware | ArmPlant::Remote).then(|| RegisteredArms {
                config_directory: config_directory.to_owned(),
                profile_directory: profile_directory.clone(),
                trace_directory: trace_directory.clone(),
                registry_directory: None,
                plant,
            });
        groups.push(PreparedGroup {
            name,
            arms,
            registered,
            deployment: group.deployment,
            media,
        });
    }
    Ok(groups)
}

pub(crate) fn check_setup(
    mut arguments: ServeArguments,
    mut web: WebSettings,
) -> anyhow::Result<()> {
    let source_path = arguments
        .config
        .as_deref()
        .context("A read-only setup check needs --config server.json")?;
    let (mut source, config_directory) = read_server_configuration(source_path)?;
    source.prepare(&config_directory, &mut arguments, &web, Purpose::Inspect)?;
    // WHY: Profile resolution can materialize registered calibrations and trace paths.
    // Preflight must not touch the live work directory or acquire a device lock.
    let scratch = tempfile::tempdir()?;
    web.recordings_directory = scratch.path().join("recordings");
    arguments.trace_directory = Some(scratch.path().join("traces"));
    let groups = prepare_groups(
        &mut source,
        &arguments,
        &config_directory,
        None,
        &web,
        scratch.path(),
    )?;
    let mut configurations = BTreeMap::new();
    for group in groups {
        let shared = source
            .shared_cameras
            .iter()
            .filter_map(|(camera, sharing)| {
                (sharing.publisher_group == group.name
                    || sharing.viewer_groups.contains(&group.name))
                .then_some(camera)
            });
        let media = &group.media;
        let target = management::defaults(
            &group.arms,
            media.cameras.keys().chain(media.usb_cameras.keys()),
            shared,
        )?;
        configurations.insert(group.name, target);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "groups": configurations,
            "unchecked": ["credentials", "network", "device_identity", "feedback", "camera_frames"]
        }))?
    );
    Ok(())
}

pub(super) fn serve(
    mut arguments: ServeArguments,
    web: &WebSettings,
    extensions: crate::ServerExtensions,
) -> anyhow::Result<()> {
    ensure!(
        arguments.config.is_some() || std::env::var_os("RUA_MANAGEMENT_TOKEN").is_none(),
        "Provide --config with explicit device bindings to manage this setup"
    );
    let configured = arguments
        .config
        .as_deref()
        .map(read_server_configuration)
        .transpose()?;
    // WHY: Automatic discovery can install calibrations. Check media prerequisites first.
    let capabilities = match &configured {
        Some((configuration, _)) if configuration.controllers.is_empty() => {
            MediaCapabilities::LocalOnly
        }
        _ => MediaCapabilities::resolve(web)?,
    };
    let (mut configuration, config_directory, discovered) = if let Some((source, directory)) =
        configured
    {
        (source, directory, None)
    } else {
        let profile_directory = arguments
            .profile_directory
            .take()
            .map_or_else(profile::default_profile_directory, Ok)?;
        let profile = arguments
            .selection
            .load_profile("auto", &profile_directory, false, None)?;
        arguments.profile_directory = Some(profile_directory);
        (
            ServerConfiguration::discovered(&profile),
            std::env::current_dir()?,
            Some(profile),
        )
    };
    configuration.prepare(&config_directory, &mut arguments, web, Purpose::Serve)?;
    if let [(name, controller)] = Vec::from_iter(&configuration.controllers).as_slice() {
        adopt_unscoped_recordings(&web.recordings_directory, controller.storage_id(name))?;
    }
    let work_directory = WorkDirectory::open(arguments.work_directory.take())?;
    let directory = work_directory.path();
    clear_simulator_arms(directory)?;
    let mut registered_arms = BTreeMap::new();
    let groups = prepare_groups(
        &mut configuration,
        &arguments,
        &config_directory,
        discovered.as_ref(),
        web,
        directory,
    )?
    .into_iter()
    .map(|prepared| {
        if let Some(registered) = prepared.registered {
            registered_arms.insert(prepared.name.clone(), registered);
        }
        Ok((
            ControllerGroup {
                name: prepared.name,
                arms: prepared.arms,
                deployment: prepared.deployment.build(&config_directory, directory)?,
            },
            prepared.media,
        ))
    })
    .collect::<anyhow::Result<Vec<_>>>()?;
    let has_simulator = prepare_simulator(directory, groups.iter().map(|(group, _)| group))?;
    let deployments = robot_deployments(
        groups,
        &mut configuration,
        web,
        has_simulator
            .then(|| directory.join(SIMULATOR_CAMERA_SOCKET))
            .as_deref(),
    )?;
    management::start(
        deployments,
        registered_arms,
        &arguments,
        &capabilities,
        directory,
        configuration.media_room_namespace,
        extensions,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured_camera_deployments(
        namespace: Option<uuid::Uuid>,
        recordings_directory: &Path,
        left_route: &str,
        storage_id: Option<&str>,
    ) -> anyhow::Result<Vec<ApiDeployment>> {
        let mut configuration_json = serde_json::json!({
            "arms": {
                "left": {},
                "right": {}
            },
            "controllers": {
                (left_route): {
                    "arms": ["left"], "deployment": {"mode": "stand_in"},
                    "media_address": "127.0.0.1:19197", "storage_id": storage_id
                },
                "right": {
                    "arms": ["right"], "deployment": {"mode": "stand_in"},
                    "media_address": "127.0.0.1:19198"
                }
            },
            "shared_cameras": {
                "overview": {"publisher_group": left_route, "viewer_groups": ["right"]}
            }
        });
        if let Some(namespace) = namespace {
            configuration_json["media_room_namespace"] = serde_json::json!(namespace);
        }
        let mut configuration: ServerConfiguration = serde_json::from_value(configuration_json)?;
        let unused_default = "127.0.0.1:1".parse()?;
        let groups = configuration
            .controllers
            .iter()
            .map(|(name, group)| {
                (
                    ControllerGroup {
                        name: name.clone(),
                        arms: Vec::new(),
                        deployment: ControllerDeployment::Local(PlantSelection::NoPhysicsStandIn {
                            lag_seconds: DEFAULT_STAND_IN_LAG_SECONDS,
                        }),
                    },
                    RobotMedia::resolve(name, group, unused_default),
                )
            })
            .collect();
        let web = WebSettings {
            local_cameras_only: false,
            camera_publish_issuer:
                hebbian_rua_server::web::CameraPublishIssuerPolicy::RequireGateway,
            recordings_directory: recordings_directory.to_path_buf(),
            recording_archive: None,
            enable_recording: false,
            media_address: None,
            disable_camera_forwarding: false,
            media_executable: "hebbian-rua-media".into(),
            room: None,
            shared_cameras: BTreeMap::new(),
            phone_page_url: String::new(),
            media_status: hebbian_rua_server::media_status::MediaStatus::default(),
        };
        robot_deployments(groups, &mut configuration, &web, None)
    }

    fn configured_camera_rooms(
        namespace: Option<uuid::Uuid>,
        recordings_directory: &Path,
    ) -> anyhow::Result<Vec<(String, String)>> {
        configured_camera_deployments(namespace, recordings_directory, "left", None)?
            .into_iter()
            .map(|deployment| {
                assert_eq!(
                    deployment.web.room.as_deref(),
                    Some(deployment.media.room.as_str())
                );
                let shared_web = deployment
                    .web
                    .shared_cameras
                    .values()
                    .next()
                    .context("Missing web camera")?;
                let shared_media = deployment
                    .media
                    .shared_cameras
                    .values()
                    .next()
                    .context("Missing media camera")?;
                assert_eq!(shared_web.room, shared_media.room);
                Ok((deployment.media.room, shared_media.room.clone()))
            })
            .collect()
    }

    #[test]
    fn storage_ids_cannot_escape_or_overlap_another_group() -> anyhow::Result<()> {
        for (left_storage, right_storage) in [
            (Some("shared"), Some("shared")),
            (Some("Shared"), Some("shared")),
            (Some("RIGHT"), None),
            (Some("../outside"), None),
        ] {
            let controllers = serde_json::from_value(serde_json::json!({
                "left": {"arms": ["left"], "deployment": {"mode": "stand_in"}, "storage_id": left_storage},
                "right": {"arms": ["right"], "deployment": {"mode": "stand_in"}, "storage_id": right_storage},
            }))?;
            assert!(validate_group_storage_ids(&controllers).is_err());
        }
        Ok(())
    }

    #[test]
    fn unscoped_recordings_move_into_the_robot_even_after_an_interrupted_move() -> anyhow::Result<()>
    {
        let recordings = tempfile::tempdir()?;
        std::fs::write(recordings.path().join("history.sqlite3"), b"history")?;
        std::fs::write(recordings.path().join("take.mcap"), b"take")?;
        // WHY: Simulate an earlier start that moved one file before it stopped.
        let interrupted = recordings
            .path()
            .join(".api-groups-adopting/api-groups/recordings/left");
        std::fs::create_dir_all(&interrupted)?;
        std::fs::write(interrupted.join("earlier.mcap"), b"earlier")?;

        adopt_unscoped_recordings(recordings.path(), "left")?;
        adopt_unscoped_recordings(recordings.path(), "left")?;

        let robot = RobotStorageRoots::new(recordings.path())
            .recordings
            .join("left");
        assert_eq!(std::fs::read(robot.join("history.sqlite3"))?, b"history");
        assert_eq!(std::fs::read(robot.join("take.mcap"))?, b"take");
        assert_eq!(std::fs::read(robot.join("earlier.mcap"))?, b"earlier");
        let mut remaining: Vec<_> = std::fs::read_dir(recordings.path())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<_>>()?;
        remaining.sort();
        assert_eq!(remaining, ["api-groups"]);
        Ok(())
    }

    #[test]
    fn renamed_controller_keeps_existing_storage() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let original = configured_camera_deployments(None, directory.path(), "left", None)?;
        let recording_path = original[0].web.recordings_directory.join("recording.mcap");
        let history_path = original[0].web.recordings_directory.join("history.sqlite3");
        std::fs::write(recording_path, b"recording")?;
        std::fs::write(history_path, b"history")?;

        let renamed =
            configured_camera_deployments(None, directory.path(), "new-route", Some("left"))?;
        let deployment = &renamed[0];
        assert_eq!(deployment.group.name, "new-route");
        assert_eq!(deployment.storage_id, "left");
        assert_eq!(
            std::fs::read(deployment.web.recordings_directory.join("recording.mcap"))?,
            b"recording"
        );
        assert_eq!(
            std::fs::read(deployment.web.recordings_directory.join("history.sqlite3"))?,
            b"history"
        );
        Ok(())
    }

    #[test]
    fn configured_camera_rooms_survive_restart_and_keep_deployments_separate() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let staging = Some(uuid::Uuid::new_v4());
        let production = Some(uuid::Uuid::new_v4());
        let first = configured_camera_rooms(staging, directory.path())?;
        assert_eq!(first, configured_camera_rooms(staging, directory.path())?);
        let other = configured_camera_rooms(production, directory.path())?;
        let ephemeral = configured_camera_rooms(None, directory.path())?;
        let ephemeral_restart = configured_camera_rooms(None, directory.path())?;
        let [
            (left_controller, left_camera),
            (right_controller, right_camera),
        ] = first.as_slice()
        else {
            anyhow::bail!("Expected two grouped deployments");
        };
        assert_ne!(left_controller, right_controller);
        assert_ne!(left_controller, left_camera);
        assert_eq!(left_camera, right_camera);
        for (first_room, other_room) in first.iter().zip(other.iter()) {
            assert_ne!(first_room.0, other_room.0);
            assert_ne!(first_room.1, other_room.1);
        }
        for (first_room, restarted_room) in ephemeral.iter().zip(ephemeral_restart.iter()) {
            assert_ne!(first_room.0, restarted_room.0);
            assert_ne!(first_room.1, restarted_room.1);
        }
        Ok(())
    }

    #[test]
    fn an_arm_uses_its_configured_calibration_and_refuses_invalid_replacements()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let profile_directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots");
        let profiles = ArmProfiles {
            config_directory: root,
            profile_directory: &profile_directory,
            discovered: None,
        };
        let arm = serde_json::from_value(serde_json::json!({
            "profile": "so101",
            "profile_arm": "arm",
            "calibration_directory": "customer-calibration",
        }))?;
        let path = hebbian_rua_so101::calibration::so_follower_calibration_path(
            &root.join("customer-calibration"),
            "arm",
        );
        std::fs::create_dir_all(path.parent().context("calibration directory")?)?;
        let mut calibration = serde_json::Map::new();
        for motor in 1..=6 {
            calibration.insert(
                motor.to_string(),
                serde_json::json!({
                    "id": motor, "drive_mode": 0, "homing_offset": 0,
                    "range_min": 1500, "range_max": 2600,
                }),
            );
        }
        std::fs::write(&path, serde_json::to_vec(&calibration)?)?;
        let configure = || {
            configured_arm(
                "arm",
                &arm,
                &ArmPlant::Hardware,
                &profiles,
                root,
                &root.join("traces"),
            )
        };
        let input = configure()?.config.into_input();
        assert!(input.lower_limits.iter().all(|limit| *limit < 0.0));
        assert!(input.upper_limits.iter().all(|limit| *limit > 0.0));
        calibration.get_mut("1").context("first motor")?["range_max"] = 4096.into();
        std::fs::write(&path, serde_json::to_vec(&calibration)?)?;
        let error = configure()
            .err()
            .context("invalid range should prevent configuration")?;
        assert!(format!("{error:#}").contains("invalid calibrated range"));
        Ok(())
    }

    fn configuration_with_pairing_paths(
        first: &Path,
        second: &Path,
    ) -> anyhow::Result<ServerConfiguration> {
        let deployment = |path: &Path| {
            serde_json::json!({
                "mode": "remote",
                "address": "127.0.0.1:8793",
                "credential_env": "RUA_CONTROLLER_CREDENTIAL",
                "tls_certificate": "unused.pem",
                "tls_key": "unused-key.pem",
                "pairing_code_file": path,
            })
        };
        Ok(serde_json::from_value(serde_json::json!({
            "arms": {"left": {}, "right": {}},
            "controllers": {
                "left": {"arms": ["left"], "deployment": deployment(first)},
                "right": {"arms": ["right"], "deployment": deployment(second)},
            },
        }))?)
    }

    #[test]
    fn setup_rejects_one_adapter_or_listener_assigned_to_two_controllers() -> anyhow::Result<()> {
        let mut source = configuration_with_pairing_paths(Path::new("one"), Path::new("two"))?;
        assert!(source.validate_assignments(Path::new(".")).is_err());
        let right = source
            .controllers
            .get_mut("right")
            .context("Missing group")?;
        if let DeploymentConfiguration::Remote {
            address,
            usb_serials,
            ..
        } = &mut right.deployment
        {
            address.set_port(8794);
            usb_serials.insert("right".into(), "7A00000001".into());
        }
        source.validate_assignments(Path::new("."))?;
        let left = source.arms.get_mut("left").context("Missing arm")?;
        left.so101_serial = Some("7A00000001".into());
        source.assign_registered_serials()?;
        assert!(source.validate_assignments(Path::new(".")).is_err());
        let separate_registry = tempfile::tempdir()?;
        source
            .arms
            .get_mut("left")
            .context("Missing arm")?
            .so101_config_directory = Some(separate_registry.path().to_owned());
        source.validate_assignments(Path::new("."))
    }

    #[test]
    fn an_arm_named_only_by_its_serial_is_built_from_the_registry() -> anyhow::Result<()> {
        let registry = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let serial = "5B7B009587";
        let entry = registry.path().join("arms").join(serial);
        std::fs::create_dir_all(&entry)?;
        std::fs::write(
            entry.join("setup.toml"),
            format!(
                "serial = \"{serial}\"\n[alignment]\njoint_offsets_radians = [0.0, 0.0, 0.0, 0.0, 0.0]\n[gripper]\nclosed_position_radians = -0.6\nopen_position_radians = 1.1\n[motor_ids]\nshoulder_pan = 1\nshoulder_lift = 2\nelbow_flex = 3\nwrist_flex = 4\nwrist_roll = 5\ngripper = 6\n"
            ),
        )?;
        let calibration: serde_json::Map<String, serde_json::Value> =
            hebbian_rua_so101::SO101_JOINT_NAMES
                .into_iter()
                .chain(["gripper"])
                .zip(1..=6)
                .map(|(joint, motor)| {
                    (
                        joint.to_owned(),
                        serde_json::json!({"id": motor, "drive_mode": 0, "homing_offset": 0, "range_min": 1023, "range_max": 3071}),
                    )
                })
                .collect();
        std::fs::write(
            entry.join("calibration.json"),
            serde_json::to_vec(&calibration)?,
        )?;
        let registered = RegisteredArms {
            config_directory: work.path().to_owned(),
            profile_directory: Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .context("Missing workspace")?
                .join("robots"),
            trace_directory: work.path().join("traces"),
            registry_directory: Some(registry.path().to_owned()),
            plant: ArmPlant::Remote,
        };
        let serial = hebbian_contracts::AdapterSerial::try_from(serial.to_owned())
            .map_err(anyhow::Error::msg)?;
        let arm = registered.build("arm1", &serial, None, work.path())?;
        assert_eq!(arm.name.as_str(), "arm1");
        assert_eq!(arm.adapter_serial, Some(serial));
        assert!(
            registered
                .build(
                    "arm2",
                    &"5B00000000"
                        .to_owned()
                        .try_into()
                        .map_err(anyhow::Error::msg)?,
                    None,
                    work.path()
                )
                .is_err(),
            "An unregistered adapter has no profile to run"
        );
        Ok(())
    }

    #[test]
    fn hosted_enrollment_accepts_multiple_arms_in_one_controller_group() -> anyhow::Result<()> {
        let configuration: ServerConfiguration = serde_json::from_value(serde_json::json!({
            "arms": {"left": {}, "right": {}},
            "controllers": {
                "pair": {
                    "arms": ["left", "right"],
                    "deployment": {
                        "mode": "remote",
                        "address": "127.0.0.1:8793",
                        "credential_env": "RUA_CONTROLLER_CREDENTIAL",
                        "tls_certificate": "unused.pem",
                        "tls_key": "unused-key.pem",
                        "pairing_code_file": "pair.pairing",
                        "pairing_issuer_credential_env": "RUA_PAIR_ISSUER"
                    }
                }
            }
        }))?;
        configuration.validate_assignments(Path::new("."))
    }

    #[test]
    fn remote_groups_cannot_share_pairing_files_through_aliases() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let file = root.join("pairing");
        let alias_dir = root.join("alias-dir");
        std::os::unix::fs::symlink(root, &alias_dir)?;

        for alias in [&file, &alias_dir.join("pairing")] {
            let mut configuration = configuration_with_pairing_paths(Path::new("pairing"), alias)?;
            assert!(configuration.resolve_pairing_files(root).is_err());
        }

        std::fs::write(&file, "")?;
        let symlink = root.join("symlink");
        std::os::unix::fs::symlink(&file, &symlink)?;
        let hard_link = root.join("hard-link");
        std::fs::hard_link(&file, &hard_link)?;
        for alias in [&symlink, &hard_link] {
            let mut configuration = configuration_with_pairing_paths(Path::new("pairing"), alias)?;
            assert!(configuration.resolve_pairing_files(root).is_err());
        }

        let mut distinct =
            configuration_with_pairing_paths(Path::new("pairing"), Path::new("other"))?;
        distinct.resolve_pairing_files(root)?;
        Ok(())
    }
}
