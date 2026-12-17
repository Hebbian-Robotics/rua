use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_contracts::{ControllerDeploymentMode, ControllerProvisioning, ProvisionedArm};
use hebbian_rua_server::controller_pairing::PairingIssuer;
use hebbian_rua_server::controller_process::PlantSelection;
use hebbian_rua_server::controller_supervisor::RemoteControllerListener;
use hebbian_rua_server::profile::{self, RobotProfile};
use hebbian_rua_server::web::WebSettings;
use server_access::new_room_name;
use sha2::{Digest, Sha256};

use super::arms::{
    ArmPlant, ArmProfiles, ArmResolutionInput, RegisteredArmBuilder, SimulatorTimeouts,
    configured_arm, validate_controller_arms,
};
use crate::controller_setup::{ConfiguredArm, DEFAULT_STAND_IN_LAG_SECONDS};
use crate::media::{MediaPlan, SIMULATOR_CAMERA_SOCKET};
use crate::run::{ApiDeployment, ControllerDeployment, ControllerGroup};

// WHY: Turns a provisioning record into a deployment the fleet can start. It
// holds the server's own settings, which no record may change.
pub(super) struct Provisioner {
    files_directory: PathBuf,
    profile_directory: PathBuf,
    trace_root: PathBuf,
    work_directory: PathBuf,
    web: WebSettings,
    default_media_address: SocketAddr,
    media_room_namespace: Option<uuid::Uuid>,
    simulator: SimulatorTimeouts,
    exclusive_resources: std::sync::Mutex<BTreeMap<String, ExclusiveControllerResources>>,
}

#[derive(Default, Clone)]
struct ExclusiveControllerResources {
    media_port: u16,
    storage_id: String,
    listener: Option<SocketAddr>,
    credential_env: Option<String>,
    credential: Option<uuid::Uuid>,
    pairing_file: Option<PathBuf>,
    pairing_identity: Option<FileIdentity>,
    local_adapters: BTreeSet<String>,
    simulator_arms: Vec<String>,
    simulator_camera: bool,
}

pub(super) enum ArmDefinitionSource<'a> {
    Provisioned(&'a BTreeMap<hebbian_contracts::Identifier, ProvisionedArm>),
    Discovered(&'a RobotProfile),
}

pub(super) struct Template {
    pub(super) deployment: ApiDeployment,
    pub(super) hardware_registered_arms: Option<RegisteredArmBuilder>,
}

pub(super) struct Directories {
    pub(super) files: PathBuf,
    pub(super) profiles: PathBuf,
    pub(super) traces: PathBuf,
    pub(super) work: PathBuf,
}

impl Provisioner {
    pub(super) fn new(
        directories: Directories,
        web: WebSettings,
        default_media_address: SocketAddr,
        media_room_namespace: Option<uuid::Uuid>,
        simulator: SimulatorTimeouts,
    ) -> Self {
        Self {
            files_directory: directories.files,
            profile_directory: directories.profiles,
            trace_root: directories.traces,
            work_directory: directories.work,
            web,
            default_media_address,
            media_room_namespace,
            simulator,
            exclusive_resources: std::sync::Mutex::default(),
        }
    }

    pub(super) fn profile_directory(&self) -> &Path {
        &self.profile_directory
    }

    pub(super) fn preview_arms_without_claiming_resources(
        &self,
        name: &str,
        provisioning: &ControllerProvisioning,
    ) -> anyhow::Result<Vec<ConfiguredArm>> {
        provisioning
            .validate()
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("Controller {name}"))?;
        let (arms, _) = self.prepare_arms(
            name,
            provisioning,
            &ArmDefinitionSource::Provisioned(&provisioning.arms),
        )?;
        Ok(arms)
    }

    fn prepare_arms(
        &self,
        name: &str,
        provisioning: &ControllerProvisioning,
        arms: &ArmDefinitionSource<'_>,
    ) -> anyhow::Result<(Vec<ConfiguredArm>, RegisteredArmBuilder)> {
        profile::validate_arm_names([name]).context("Invalid controller name")?;
        let plant = ArmPlant::of(&provisioning.deployment, &self.simulator);
        // CONSTRAINT: Trace directories are keyed by controller name, not storage ID.
        let trace_directory = isolated_directory(&self.trace_root, name)?;
        // INVARIANT: A rejected simulator cannot overwrite another controller's files.
        let directory = isolated_directory(&self.work_directory.join("controllers"), name)?;
        let registered = RegisteredArmBuilder {
            profile_directory: self.profile_directory.clone(),
            trace_directory: trace_directory.clone(),
            registry_directory_override: None,
            plant: plant.clone(),
        };
        let configured = self
            .arms(
                name,
                arms,
                &plant,
                &registered,
                &directory,
                &trace_directory,
            )
            .with_context(|| format!("Controller {name}"))?;
        validate_controller_arms(name, &configured)?;
        Ok((configured, registered))
    }

    fn exclusive_resources_lock(
        &self,
    ) -> std::sync::MutexGuard<'_, BTreeMap<String, ExclusiveControllerResources>> {
        self.exclusive_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn template(
        &self,
        name: &str,
        provisioning: &ControllerProvisioning,
        arms: &ArmDefinitionSource<'_>,
    ) -> anyhow::Result<Template> {
        if let ArmDefinitionSource::Provisioned(_) = arms {
            provisioning
                .validate()
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("Controller {name}"))?;
        }
        let (configured, registered) = self.prepare_arms(name, provisioning, arms)?;
        let storage_id = provisioning
            .storage_id
            .as_ref()
            .map_or(name, |storage_id| storage_id.as_str())
            .to_owned();
        let media_address = provisioning
            .media_address
            .unwrap_or(self.default_media_address);
        let mut resources = self.exclusive_resources_for(
            name,
            provisioning,
            &storage_id,
            media_address,
            &configured,
        )?;
        let deployment =
            self.deployment(name, &provisioning.deployment, &configured, &mut resources)?;
        let group = ControllerGroup {
            name: name.to_owned(),
            arms: configured,
            deployment,
        };
        resources.simulator_camera = group.runs_simulator() && self.simulator_camera_free(name);
        let mut deployment = self.media(
            group,
            provisioning,
            storage_id,
            media_address,
            resources.simulator_camera,
        )?;
        self.hold(name, resources, &mut deployment.group.arms)?;
        Ok(Template {
            deployment,
            hardware_registered_arms: registered.plant.drives_hardware().then_some(registered),
        })
    }

    fn arms(
        &self,
        name: &str,
        arms: &ArmDefinitionSource<'_>,
        plant: &ArmPlant,
        registered: &RegisteredArmBuilder,
        directory: &Path,
        trace_directory: &Path,
    ) -> anyhow::Result<Vec<ConfiguredArm>> {
        let configured = |arm_name: &str, arm: &ArmResolutionInput, discovered| {
            configured_arm(
                arm_name,
                arm,
                plant,
                &ArmProfiles {
                    profile_directory: &self.profile_directory,
                    relative_profile_base_directory: &self.files_directory,
                    discovered,
                },
                directory,
                trace_directory,
            )
            .with_context(|| format!("Controller {name}, arm {arm_name}"))
        };
        match arms {
            ArmDefinitionSource::Discovered(profile) => profile
                .arms
                .iter()
                .map(|arm_name| {
                    let arm = ArmResolutionInput {
                        profile: "auto".into(),
                        profile_arm: arm_name.clone(),
                        so101_serial: None,
                        base_pose: None,
                        mirror_so101_serial: None,
                        so101_config_directory: None,
                    };
                    configured(arm_name, &arm, Some(*profile))
                })
                .collect(),
            ArmDefinitionSource::Provisioned(arms) => arms
                .iter()
                .map(|(arm_name, arm)| match arm {
                    ProvisionedArm::Registered { serial, base_pose } => {
                        registered.build(arm_name.as_str(), serial, *base_pose, directory)
                    }
                    ProvisionedArm::Profile {
                        profile,
                        profile_arm,
                        mirror_serial,
                        base_pose,
                    } => {
                        let arm = ArmResolutionInput {
                            profile: profile.clone(),
                            profile_arm: profile_arm.clone(),
                            so101_serial: None,
                            base_pose: *base_pose,
                            mirror_so101_serial: mirror_serial.as_ref().map(ToString::to_string),
                            so101_config_directory: None,
                        };
                        configured(arm_name.as_str(), &arm, None)
                    }
                })
                .collect(),
        }
    }

    fn exclusive_resources_for(
        &self,
        name: &str,
        provisioning: &ControllerProvisioning,
        storage_id: &str,
        media_address: SocketAddr,
        arms: &[ConfiguredArm],
    ) -> anyhow::Result<ExclusiveControllerResources> {
        profile::validate_arm_names([storage_id]).context("Invalid controller storage ID")?;
        ensure!(
            provisioning.media_address.is_none()
                || (media_address.ip().is_loopback() && media_address.port() != 0),
            "Controller {name} needs a loopback media_address with a port"
        );
        let mut resources = ExclusiveControllerResources {
            media_port: media_address.port(),
            storage_id: storage_id.to_ascii_lowercase(),
            ..ExclusiveControllerResources::default()
        };
        match &provisioning.deployment {
            ControllerDeploymentMode::Hardware => {
                resources.local_adapters = arms
                    .iter()
                    .filter_map(|arm| arm.adapter_serial.as_ref())
                    .map(|serial| serial.as_str().to_ascii_lowercase())
                    .collect();
            }
            ControllerDeploymentMode::Simulator => {
                resources.simulator_arms = arms
                    .iter()
                    .map(|arm| arm.name.as_str().to_owned())
                    .collect();
            }
            ControllerDeploymentMode::StandIn => {}
            ControllerDeploymentMode::Remote {
                address,
                credential_env,
                pairing_code_file,
                ..
            } => {
                resources.listener = (address.port() != 0).then_some(*address);
                resources.credential_env = Some(credential_env.to_string());
                if let Some(file) = pairing_code_file {
                    let (location, identity) =
                        pairing_file_location(&self.files_directory.join(file.as_str()))
                            .with_context(|| format!("Controller {name} pairing code file"))?;
                    resources.pairing_file = Some(location);
                    resources.pairing_identity = identity;
                }
            }
        }
        Ok(resources)
    }

    // INVARIANT: Checked and recorded under one lock, so two controllers that
    // start together cannot both take the same resource.
    fn hold(
        &self,
        name: &str,
        resources: ExclusiveControllerResources,
        arms: &mut [ConfiguredArm],
    ) -> anyhow::Result<()> {
        let mut exclusive_resources = self.exclusive_resources_lock();
        ensure!(
            self.web.room.is_none() || exclusive_resources.keys().all(|other| other == name),
            "Each controller gets its own LiveKit room. Remove --room to serve several controllers"
        );
        for (other, held) in exclusive_resources
            .iter()
            .filter(|(other, _)| *other != name)
        {
            let conflict = if held.media_port == resources.media_port {
                Some("media port. Give each controller its own media_address")
            } else if held.storage_id == resources.storage_id {
                Some("storage ID")
            } else if held.listener.is_some() && held.listener == resources.listener {
                Some("listener address")
            } else if held.credential_env.is_some()
                && held.credential_env == resources.credential_env
            {
                Some("credential variable")
            } else if held.credential.is_some() && held.credential == resources.credential {
                Some("credential")
            } else if (held.pairing_file.is_some() && held.pairing_file == resources.pairing_file)
                || (held.pairing_identity.is_some()
                    && held.pairing_identity == resources.pairing_identity)
            {
                Some("pairing code file")
            } else if held.simulator_camera && resources.simulator_camera {
                Some("simulator camera socket")
            } else if !held.local_adapters.is_disjoint(&resources.local_adapters) {
                Some("USB adapter")
            } else if held
                .simulator_arms
                .iter()
                .any(|arm| resources.simulator_arms.contains(arm))
            {
                Some("simulator arm name")
            } else {
                None
            };
            if let Some(resource) = conflict {
                anyhow::bail!("Controller {name} uses the same {resource} as controller {other}");
            }
        }
        if !resources.simulator_arms.is_empty() {
            for arm in arms {
                let destination = self
                    .work_directory
                    .join(format!("{}.json", arm.name.as_str()));
                std::fs::rename(&arm.config_path, &destination)?;
                arm.config_path = destination;
            }
        }
        exclusive_resources.insert(name.to_owned(), resources);
        self.publish_simulator_arms(&exclusive_resources)
    }

    pub(super) fn release(&self, name: &str) {
        let mut exclusive_resources = self.exclusive_resources_lock();
        if exclusive_resources.remove(name).is_some()
            && let Err(error) = self.publish_simulator_arms(&exclusive_resources)
        {
            tracing::warn!(%error, "Could not update the simulator arm list");
        }
    }

    // CONSTRAINT: The simulator serves one plant socket per arm in the work
    // directory, so it reads every simulator controller's arms from one list.
    fn publish_simulator_arms(
        &self,
        exclusive_resources: &BTreeMap<String, ExclusiveControllerResources>,
    ) -> anyhow::Result<()> {
        let arms: Vec<&str> = exclusive_resources
            .values()
            .flat_map(|resources| &resources.simulator_arms)
            .map(String::as_str)
            .collect();
        if arms.is_empty() {
            return crate::serve::clear_simulator_arms(&self.work_directory);
        }
        crate::serve::publish_simulator_arm_names(&self.work_directory, &arms)
    }

    fn deployment(
        &self,
        controller: &str,
        mode: &ControllerDeploymentMode,
        arms: &[ConfiguredArm],
        resources: &mut ExclusiveControllerResources,
    ) -> anyhow::Result<ControllerDeployment> {
        let plant = match mode {
            ControllerDeploymentMode::Hardware => PlantSelection::ConfiguredHardware,
            ControllerDeploymentMode::Simulator => PlantSelection::Simulator {
                socket_directory: self.work_directory.clone(),
            },
            ControllerDeploymentMode::StandIn => PlantSelection::NoPhysicsStandIn {
                lag_seconds: DEFAULT_STAND_IN_LAG_SECONDS,
            },
            ControllerDeploymentMode::Remote {
                address,
                credential_env,
                tls_certificate,
                tls_key,
                pairing_code_file: _,
                pairing_issuer_credential_env,
            } => {
                let credential = controller_credential(controller, credential_env.as_str())
                    .context("The provisioned controller credential")?;
                resources.credential = Some(credential);
                let pairing_issuer = pairing_issuer_credential_env
                    .as_ref()
                    .map(|variable| {
                        let code_file = resources
                            .pairing_file
                            .clone()
                            .context("A pairing issuer requires pairing_code_file")?;
                        let issuer_credential = random_credential(variable.as_str())
                            .context("The pairing issuer credential")?;
                        ensure!(
                            issuer_credential != credential,
                            "The pairing issuer credential must differ from the controller's"
                        );
                        Ok(PairingIssuer::new(code_file, issuer_credential))
                    })
                    .transpose()?;
                let read_secret = |file: &hebbian_contracts::SecretFile| {
                    let path = self.files_directory.join(file.as_str());
                    std::fs::read(&path).with_context(|| format!("Read {}", path.display()))
                };
                return Ok(ControllerDeployment::Remote(Box::new(
                    RemoteControllerListener {
                        activation: None,
                        address: *address,
                        credential,
                        usb_serials: arms
                            .iter()
                            .filter_map(|arm| {
                                arm.adapter_serial.as_ref().map(|serial| {
                                    (arm.name.as_str().to_owned(), serial.to_string())
                                })
                            })
                            .collect(),
                        pairing_code_file: resources.pairing_file.clone(),
                        pairing_issuer,
                        trace_directories: BTreeMap::new(),
                        trace_archive: None,
                        reported_board: std::sync::Arc::new(tokio::sync::watch::Sender::new(None)),
                        identity: tonic::transport::Identity::from_pem(
                            read_secret(tls_certificate)?,
                            read_secret(tls_key)?,
                        ),
                    },
                )));
            }
        };
        Ok(ControllerDeployment::Local(plant))
    }

    fn media(
        &self,
        group: ControllerGroup,
        provisioning: &ControllerProvisioning,
        storage_id: String,
        media_address: SocketAddr,
        simulator_camera: bool,
    ) -> anyhow::Result<ApiDeployment> {
        let web = &self.web;
        let room = match &web.room {
            Some(room) => room.clone(),
            None => grouped_media_room(
                self.media_room_namespace,
                MediaRoomKind::Controller,
                &group.name,
            ),
        };
        let recordings_root = RobotStorageRoots::new(&web.recordings_directory).recordings;
        let group_web = WebSettings {
            camera_publish_issuer: provisioning.camera_publish_issuer,
            room: Some(room.clone()),
            shared_cameras: BTreeMap::new(),
            media_address: Some(media_address),
            recordings_directory: isolated_directory(&recordings_root, &storage_id)?,
            media_status: hebbian_rua_server::media_status::MediaStatus::default(),
            ..web.clone()
        };
        // CONSTRAINT: The simulator publishes frames to one socket in the work
        // directory. Only one simulator controller can own it.
        let simulator_camera_socket =
            simulator_camera.then(|| self.work_directory.join(SIMULATOR_CAMERA_SOCKET));
        let media = MediaPlan {
            executable: web.media_executable.clone(),
            address: media_address,
            room,
            shared_cameras: BTreeMap::new(),
            cameras: provisioning.cameras.clone(),
            usb_cameras: provisioning.usb_cameras.clone(),
            simulator_camera_socket,
        };
        Ok(ApiDeployment {
            composition: None,
            activation_directory: None,
            storage_id,
            group,
            web: group_web,
            media,
        })
    }

    fn simulator_camera_free(&self, name: &str) -> bool {
        !self
            .exclusive_resources_lock()
            .iter()
            .any(|(other, held)| other != name && held.simulator_camera)
    }
}

fn controller_credential(controller: &str, variable: &str) -> anyhow::Result<uuid::Uuid> {
    if let Some(binding) = variable.strip_prefix("RUA_DERIVED_") {
        let id = uuid::Uuid::parse_str(controller)
            .context("Derived credentials require a controller UUID")?;
        ensure!(
            controller == id.to_string() && binding == id.simple().to_string().to_ascii_uppercase(),
            "Derived credential does not belong to this controller"
        );
        let root =
            std::env::var("RUA_CONTROLLER_ROOT_KEY").context("Missing controller root key")?;
        return derive_controller_credential(id, &root);
    }
    random_credential(variable)
}

fn derive_controller_credential(controller: uuid::Uuid, root: &str) -> anyhow::Result<uuid::Uuid> {
    use hmac::{Hmac, KeyInit, Mac};

    let mut key = [0u8; 32];
    hex::decode_to_slice(root, &mut key)
        .map_err(|_| anyhow::anyhow!("Expected a 32-byte hex controller root key"))?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key)
        .map_err(|_| anyhow::anyhow!("Invalid controller root key"))?;
    mac.update(b"rua/controller-credential/v1\0");
    mac.update(controller.as_bytes());
    let digest = mac.finalize().into_bytes();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Ok(uuid::Builder::from_random_bytes(bytes).into_uuid())
}

fn random_credential(variable: &str) -> anyhow::Result<uuid::Uuid> {
    let credential = std::env::var(variable)
        .with_context(|| format!("Missing credential in {variable}"))?
        .parse::<uuid::Uuid>()
        .with_context(|| format!("{variable} must hold a UUID"))?;
    ensure!(
        credential.get_version() == Some(uuid::Version::Random),
        "{variable} must hold a randomly generated UUID"
    );
    Ok(credential)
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

pub(super) fn isolated_directory(root: &Path, group: &str) -> anyhow::Result<PathBuf> {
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

// INVARIANT: These storage paths predate the one-robot-per-API model and must not
// change, or hosted robots lose their data.
pub(super) struct RobotStorageRoots {
    recordings: PathBuf,
    pub(super) default_traces: PathBuf,
}

impl RobotStorageRoots {
    pub(super) fn new(recordings_directory: &Path) -> Self {
        let root = recordings_directory.join("api-groups");
        Self {
            recordings: root.join("recordings"),
            default_traces: root.join("traces"),
        }
    }
}

#[cfg(test)]
mod managed_credentials {
    use super::*;

    #[test]
    fn derived_credentials_are_stable_scoped_and_match_the_deployment_client() -> anyhow::Result<()>
    {
        let root = hex::encode((0u8..32).collect::<Vec<_>>());
        let first = uuid::Uuid::from_u128(1);
        let second = uuid::Uuid::from_u128(2);
        let credential = derive_controller_credential(first, &root)?;
        assert_eq!(
            credential.to_string(),
            "3ea569b2-2e4f-4008-84fd-251edaa2791f"
        );
        assert_ne!(credential, derive_controller_credential(second, &root)?);
        assert_ne!(
            credential,
            derive_controller_credential(first, &"ab".repeat(32))?
        );
        assert!(derive_controller_credential(first, "bad").is_err());
        assert!(
            controller_credential(
                &first.to_string(),
                &format!("RUA_DERIVED_{}", second.simple())
            )
            .is_err()
        );
        Ok(())
    }
}
