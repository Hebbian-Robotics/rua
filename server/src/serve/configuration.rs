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
use hebbian_rua_server::web::{MediaCapabilities, SharedCameraRoom, WebSettings};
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
    api_groups: Option<BTreeMap<String, GroupMediaConfiguration>>,
    media_room_namespace: Option<uuid::Uuid>,
    #[serde(default)]
    shared_cameras: BTreeMap<CameraName, SharedCameraConfiguration>,
    #[serde(default)]
    cameras: BTreeMap<String, String>,
    #[serde(default)]
    usb_cameras: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedCameraConfiguration {
    publisher_group: String,
    viewer_groups: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupMediaConfiguration {
    storage_id: Option<String>,
    media_address: SocketAddr,
    #[serde(default)]
    camera_publish_issuer: hebbian_rua_server::web::CameraPublishIssuerPolicy,
    #[serde(default)]
    cameras: BTreeMap<String, String>,
    #[serde(default)]
    usb_cameras: BTreeMap<String, String>,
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
                },
            )]),
            api_groups: None,
            media_room_namespace: None,
            shared_cameras: BTreeMap::new(),
            cameras: profile.cameras.clone(),
            usb_cameras: profile.usb_cameras.clone(),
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
        arguments: &ServeArguments,
        web: &WebSettings,
        purpose: Purpose,
    ) -> anyhow::Result<()> {
        self.assign_registered_serials()?;
        self.validate_assignments(config_directory)?;
        self.resolve_pairing_files(config_directory)?;
        // INVARIANT: With no controllers there is no implicit shared API or media room.
        if self.controllers.is_empty() {
            self.api_groups.get_or_insert_default();
        }
        self.validate_api_groups(arguments, web, purpose)
    }

    fn validate_api_groups(
        &self,
        arguments: &ServeArguments,
        web: &WebSettings,
        purpose: Purpose,
    ) -> anyhow::Result<()> {
        let Some(api_groups) = &self.api_groups else {
            ensure!(
                self.shared_cameras.is_empty(),
                "Shared cameras require API groups"
            );
            return Ok(());
        };
        ensure!(
            self.shared_cameras.is_empty() || !web.local_cameras_only,
            "Shared cameras require LiveKit"
        );
        validate_group_storage_ids(api_groups)?;
        for (camera, sharing) in &self.shared_cameras {
            ensure!(
                api_groups.contains_key(&sharing.publisher_group)
                    && sharing
                        .viewer_groups
                        .iter()
                        .all(|group| api_groups.contains_key(group)),
                "Shared camera {} refers to an unknown API group",
                camera.as_str()
            );
            for group in &sharing.viewer_groups {
                if group != &sharing.publisher_group {
                    let media = &api_groups[group];
                    ensure!(
                        !media.cameras.contains_key(camera.as_str())
                            && !media.usb_cameras.contains_key(camera.as_str()),
                        "API group {group} already has a camera named {}",
                        camera.as_str()
                    );
                }
            }
        }
        ensure!(
            api_groups.keys().eq(self.controllers.keys()),
            "API groups must match the configured controller groups"
        );
        ensure!(
            self.cameras.is_empty()
                && self.usb_cameras.is_empty()
                && arguments.cameras.is_empty()
                && web.room.is_none(),
            "Configure cameras per API group and let the server assign an independent LiveKit room"
        );
        let mut ports = BTreeSet::new();
        let mut remote_credentials = BTreeSet::new();
        let mut credential_names = BTreeSet::new();
        for (name, media) in api_groups {
            ensure!(
                media.media_address.ip().is_loopback()
                    && media.media_address.port() != 0
                    && ports.insert(media.media_address.port()),
                "API group {name} needs a unique loopback media port"
            );
            if let DeploymentConfiguration::Remote { credential_env, .. } =
                &self.controllers[name].deployment
            {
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
                    DeploymentConfiguration::Hardware
                    | DeploymentConfiguration::Simulator
                    | DeploymentConfiguration::StandIn => self.arms[arm].so101_serial.as_ref(),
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

enum TraceStorage<'a> {
    Standard { arm_count: usize },
    Isolated(&'a Path),
}

impl TraceStorage<'_> {
    fn directory(&self, name: &str, trace_root: &Path) -> PathBuf {
        match self {
            Self::Isolated(directory) => directory.to_path_buf(),
            Self::Standard { arm_count: 1 } => trace_root.join(name),
            Self::Standard { .. } => trace_root.to_path_buf(),
        }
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

fn configured_arm(
    name: &str,
    arm: &ArmConfiguration,
    deployment: &DeploymentConfiguration,
    arguments: &ServeArguments,
    profiles: &ArmProfiles<'_>,
    work_directory: &Path,
    trace_storage: &TraceStorage<'_>,
) -> anyhow::Result<ConfiguredArm> {
    let registry_calibration = work_directory.join("registered-calibration").join(name);
    let (robot, profile_arm, calibration_root) =
        resolve_arm_profile(arm, profiles, &registry_calibration)?;
    let joint_limits = match deployment {
        DeploymentConfiguration::Hardware | DeploymentConfiguration::Remote { .. } => {
            JointLimitSource::Calibration
        }
        DeploymentConfiguration::Simulator | DeploymentConfiguration::StandIn => {
            JointLimitSource::Urdf
        }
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
            matches!(
                deployment,
                DeploymentConfiguration::Simulator | DeploymentConfiguration::StandIn
            ),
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
    let uses_local_hardware = matches!(deployment, DeploymentConfiguration::Hardware);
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
    if matches!(deployment, DeploymentConfiguration::Simulator) {
        input.sim_plant = Some(SimPlantConfig {
            connect_timeout_seconds: arguments.simulator_connect_seconds,
            reply_timeout_seconds: arguments.simulator_reply_seconds,
            real_time: true,
        });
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
    let trace_root = arguments
        .trace_directory
        .as_deref()
        .unwrap_or_else(|| Path::new(&input.trace_directory));
    input.trace_directory = trace_storage
        .directory(name, trace_root)
        .to_string_lossy()
        .into_owned();
    write_arm_config(name, work_directory, input, uses_local_hardware)
}

fn read_server_configuration(path: &Path) -> anyhow::Result<(ServerConfiguration, PathBuf)> {
    let path =
        std::fs::canonicalize(path).with_context(|| format!("Cannot open {}", path.display()))?;
    let configuration = crate::tools::read_json(&path)?;
    let directory = path
        .parent()
        .context("Server config has no parent directory")?
        .to_owned();
    Ok((configuration, directory))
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

fn prepare_simulator(directory: &Path, groups: &[ControllerGroup]) -> anyhow::Result<bool> {
    let simulator_arms: Vec<_> = groups
        .iter()
        .filter(|group| {
            matches!(
                group.deployment,
                ControllerDeployment::Local(PlantSelection::Simulator { .. })
            )
        })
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
    api_groups: &BTreeMap<String, GroupMediaConfiguration>,
) -> anyhow::Result<()> {
    let mut storage_ids = BTreeSet::new();
    for (name, configuration) in api_groups {
        let storage_id = configuration.storage_id.as_deref().unwrap_or(name);
        profile::validate_arm_names([storage_id]).context("Invalid API group storage ID")?;
        ensure!(
            storage_ids.insert(storage_id.to_ascii_lowercase()),
            "API group storage IDs must be distinct regardless of case: {storage_id:?}"
        );
    }
    Ok(())
}

fn group_api_deployments(
    groups: Vec<ControllerGroup>,
    configuration: &mut ServerConfiguration,
    web: &WebSettings,
) -> anyhow::Result<Vec<ApiDeployment>> {
    let mut api_groups = configuration
        .api_groups
        .take()
        .context("Missing API groups")?;
    let media_room_namespace = configuration.media_room_namespace;
    let recordings_root = web
        .recordings_directory
        .join("api-groups")
        .join("recordings");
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
    groups
        .into_iter()
        .map(|group| {
            let name = group.name.clone();
            let media_config = api_groups
                .remove(&name)
                .context("Missing validated API group")?;
            let storage_id = media_config.storage_id.unwrap_or_else(|| name.clone());
            let room = grouped_media_room(media_room_namespace, MediaRoomKind::Controller, &name);
            let shared_cameras: BTreeMap<_, _> = camera_rooms
                .iter()
                .filter_map(|(camera, configuration, room, recording_notice)| {
                    let can_publish = configuration.publisher_group == name;
                    (can_publish || configuration.viewer_groups.contains(&name)).then(|| {
                        (
                            camera.clone(),
                            SharedCameraRoom {
                                room: room.clone(),
                                can_publish,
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
                recordings_directory: isolated_directory(&recordings_root, &storage_id)?,
                media_status: hebbian_rua_server::media_status::MediaStatus::default(),
                ..web.clone()
            };
            let media = MediaPlan {
                executable: web.media_executable.clone(),
                address: media_config.media_address,
                room,
                shared_cameras,
                cameras: media_config.cameras,
                usb_cameras: media_config.usb_cameras,
                simulator_camera_socket: None,
            };
            Ok(ApiDeployment {
                activation_directory: None,
                storage_scope: Some(storage_id),
                groups: vec![group],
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
    deployment: DeploymentConfiguration,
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
    let default_trace_root = web.recordings_directory.join("api-groups").join("traces");
    let trace_root = arguments
        .trace_directory
        .as_deref()
        .unwrap_or(&default_trace_root);
    let isolated_trace_root = configuration.api_groups.is_some().then_some(trace_root);
    let mut groups = Vec::new();
    for (name, group) in std::mem::take(&mut configuration.controllers) {
        let isolated_trace_directory = isolated_trace_root
            .map(|root| isolated_directory(root, &name))
            .transpose()?;
        let arm_count = group.arms.len();
        let trace_storage = isolated_trace_directory
            .as_deref()
            .map_or(TraceStorage::Standard { arm_count }, TraceStorage::Isolated);
        let mut arms = Vec::with_capacity(arm_count);
        for arm_name in group.arms {
            let arm = configuration
                .arms
                .get(&arm_name)
                .context("Missing validated arm")?;
            arms.push(
                configured_arm(
                    &arm_name,
                    arm,
                    &group.deployment,
                    arguments,
                    &profiles,
                    directory,
                    &trace_storage,
                )
                .with_context(|| format!("Controller {name}, arm {arm_name}"))?,
            );
        }
        validate_controller_arms(&name, &arms)?;
        groups.push(PreparedGroup {
            name,
            arms,
            deployment: group.deployment,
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
    source.prepare(&config_directory, &arguments, &web, Purpose::Inspect)?;
    // WHY: Profile resolution can materialize registered calibrations and trace paths.
    // Preflight must not touch the live work directory or acquire a device lock.
    let scratch = tempfile::tempdir()?;
    web.recordings_directory = scratch.path().join("recordings");
    arguments.trace_directory = Some(scratch.path().join("traces"));
    apply_camera_overrides(
        &mut source.cameras,
        &mut source.usb_cameras,
        std::mem::take(&mut arguments.cameras),
    );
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
        let (fixed, usb) = source
            .api_groups
            .as_ref()
            .and_then(|groups| groups.get(&group.name))
            .map_or((&source.cameras, &source.usb_cameras), |media| {
                (&media.cameras, &media.usb_cameras)
            });
        let shared = source
            .shared_cameras
            .iter()
            .filter_map(|(camera, sharing)| {
                (sharing.publisher_group == group.name
                    || sharing.viewer_groups.contains(&group.name))
                .then_some(camera)
            });
        let target = management::defaults(&group.arms, fixed.keys().chain(usb.keys()), shared)?;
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
    mut web: WebSettings,
    workspace_catalog: Option<crate::workspace_catalog::WorkspaceCatalogFactory>,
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
        _ => MediaCapabilities::resolve(&web)?,
    };
    web.media_address = Some(arguments.media_address);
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
    configuration.prepare(&config_directory, &arguments, &web, Purpose::Serve)?;
    let work_directory = WorkDirectory::open(arguments.work_directory.take())?;
    let directory = work_directory.path();
    clear_simulator_arms(directory)?;
    let groups = prepare_groups(
        &mut configuration,
        &arguments,
        &config_directory,
        discovered.as_ref(),
        &web,
        directory,
    )?
    .into_iter()
    .map(|prepared| {
        Ok(ControllerGroup {
            name: prepared.name,
            arms: prepared.arms,
            deployment: prepared.deployment.build(&config_directory, directory)?,
        })
    })
    .collect::<anyhow::Result<Vec<_>>>()?;
    let has_simulator = prepare_simulator(directory, &groups)?;
    if configuration.api_groups.is_some() {
        let deployments = group_api_deployments(groups, &mut configuration, &web)?;
        return management::start(
            deployments,
            &arguments,
            &capabilities,
            directory,
            workspace_catalog,
        );
    }
    let room = web.room.get_or_insert_with(new_room_name).clone();
    let mut cameras = configuration.cameras;
    let mut usb_cameras = configuration.usb_cameras;
    apply_camera_overrides(
        &mut cameras,
        &mut usb_cameras,
        std::mem::take(&mut arguments.cameras),
    );
    let media = MediaPlan {
        executable: web.media_executable.clone(),
        address: arguments.media_address,
        room,
        shared_cameras: BTreeMap::new(),
        cameras,
        usb_cameras,
        simulator_camera_socket: has_simulator.then(|| directory.join(SIMULATOR_CAMERA_SOCKET)),
    };
    management::start(
        vec![ApiDeployment {
            activation_directory: None,
            storage_scope: None,
            groups,
            web,
            media,
        }],
        &arguments,
        &capabilities,
        directory,
        workspace_catalog,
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
                (left_route): {"arms": ["left"], "deployment": {"mode": "stand_in"}},
                "right": {"arms": ["right"], "deployment": {"mode": "stand_in"}}
            },
            "api_groups": {
                (left_route): {"media_address": "127.0.0.1:19197", "storage_id": storage_id},
                "right": {"media_address": "127.0.0.1:19198"}
            },
            "shared_cameras": {
                "overview": {"publisher_group": left_route, "viewer_groups": ["right"]}
            }
        });
        if let Some(namespace) = namespace {
            configuration_json["media_room_namespace"] = serde_json::json!(namespace);
        }
        let mut configuration: ServerConfiguration = serde_json::from_value(configuration_json)?;
        let groups = configuration
            .controllers
            .keys()
            .map(|name| ControllerGroup {
                name: name.clone(),
                arms: Vec::new(),
                deployment: ControllerDeployment::Local(PlantSelection::NoPhysicsStandIn {
                    lag_seconds: DEFAULT_STAND_IN_LAG_SECONDS,
                }),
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
        group_api_deployments(groups, &mut configuration, &web)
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
            let api_groups = serde_json::from_value(serde_json::json!({
                "left": {"media_address": "127.0.0.1:19197", "storage_id": left_storage},
                "right": {"media_address": "127.0.0.1:19198", "storage_id": right_storage},
            }))?;
            assert!(validate_group_storage_ids(&api_groups).is_err());
        }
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
        assert_eq!(deployment.groups[0].name, "new-route");
        assert_eq!(deployment.storage_scope.as_deref(), Some("left"));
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
        let arguments = ServeArguments {
            config: None,
            configuration_directory: None,
            selection: SelectionArguments::default(),
            profile_directory: None,
            http_address: "127.0.0.1:0".into(),
            media_address: "127.0.0.1:0".parse()?,
            cameras: Vec::new(),
            work_directory: None,
            trace_directory: None,
            simulator_connect_seconds: 30.0,
            simulator_reply_seconds: 5.0,
        };
        let configure = || {
            configured_arm(
                "arm",
                &arm,
                &DeploymentConfiguration::Hardware,
                &arguments,
                &profiles,
                root,
                &TraceStorage::Standard { arm_count: 1 },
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
