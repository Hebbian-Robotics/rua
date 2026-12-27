use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_contracts::{
    ControllerDeploymentMode, ControllerProvisioning, ProvisionedControlGroup,
};
use hebbian_rua_server::controller_pairing::PairingIssuer;
use hebbian_rua_server::controller_process::PlantSelection;
use hebbian_rua_server::controller_supervisor::RemoteControllerListener;
use hebbian_rua_server::profile::{self, RobotProfile};
use hebbian_rua_server::web::WebSettings;
use server_access::new_room_name;
use sha2::{Digest, Sha256};

use super::control_groups::{
    ControlGroupPlant, ControlGroupProfiles, ControlGroupResolutionInput,
    RegisteredControlGroupBuilder, SimulatorTimeouts, configured_control_group,
    validate_controller_members,
};
use crate::controller_setup::{ConfiguredControlGroup, DEFAULT_STAND_IN_LAG_SECONDS};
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
    credential: Option<uuid::Uuid>,
    pairing_file: Option<PathBuf>,
    pairing_identity: Option<FileIdentity>,
    local_adapters: BTreeSet<String>,
    simulator_control_groups: Vec<String>,
    simulator_camera: bool,
}

pub(super) enum ControlGroupDefinitionSource<'a> {
    Provisioned,
    Discovered(&'a RobotProfile),
}

pub(super) struct Template {
    pub(super) deployment: ApiDeployment,
    pub(super) registered_control_groups: RegisteredControlGroupBuilder,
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

    pub(super) fn preview_control_groups_without_claiming_resources(
        &self,
        name: &str,
        provisioning: &ControllerProvisioning,
    ) -> anyhow::Result<Vec<ConfiguredControlGroup>> {
        let (control_groups, _) = self.prepare_control_groups(
            name,
            provisioning,
            &ControlGroupDefinitionSource::Provisioned,
        )?;
        Ok(control_groups)
    }

    fn prepare_control_groups(
        &self,
        name: &str,
        provisioning: &ControllerProvisioning,
        control_groups: &ControlGroupDefinitionSource<'_>,
    ) -> anyhow::Result<(Vec<ConfiguredControlGroup>, RegisteredControlGroupBuilder)> {
        profile::validate_control_group_names([name]).context("Invalid controller name")?;
        let plant = ControlGroupPlant::of(&provisioning.deployment, &self.simulator);
        // CONSTRAINT: Trace directories are keyed by controller name, not storage ID.
        let trace_directory = isolated_directory(&self.trace_root, name)?;
        // INVARIANT: A rejected simulator cannot overwrite another controller's files.
        let directory = isolated_directory(&self.work_directory.join("controllers"), name)?;
        let registered = RegisteredControlGroupBuilder {
            profile_directory: self.profile_directory.clone(),
            trace_directory: trace_directory.clone(),
            registry_directory_override: None,
            plant: plant.clone(),
        };
        let configured = self
            .control_groups(
                provisioning,
                control_groups,
                &plant,
                &registered,
                &directory,
                &trace_directory,
            )
            .with_context(|| format!("Controller {name}"))?;
        validate_controller_members(name, &plant, &configured)?;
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
        control_groups: &ControlGroupDefinitionSource<'_>,
    ) -> anyhow::Result<Template> {
        let (configured, registered) =
            self.prepare_control_groups(name, provisioning, control_groups)?;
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
            control_groups: configured,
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
        self.hold(name, resources, &mut deployment.group.control_groups)?;
        Ok(Template {
            deployment,
            registered_control_groups: registered,
        })
    }

    fn control_groups(
        &self,
        provisioning: &ControllerProvisioning,
        control_groups: &ControlGroupDefinitionSource<'_>,
        plant: &ControlGroupPlant,
        registered: &RegisteredControlGroupBuilder,
        directory: &Path,
        trace_directory: &Path,
    ) -> anyhow::Result<Vec<ConfiguredControlGroup>> {
        let configured =
            |control_group_name: &str, control_group: &ControlGroupResolutionInput, discovered| {
                configured_control_group(
                    control_group_name,
                    control_group,
                    plant,
                    &ControlGroupProfiles {
                        profile_directory: &self.profile_directory,
                        relative_profile_base_directory: &self.files_directory,
                        discovered,
                    },
                    directory,
                    trace_directory,
                )
                .with_context(|| format!("Control group {control_group_name}"))
            };
        match control_groups {
            ControlGroupDefinitionSource::Discovered(profile) => profile
                .control_groups
                .iter()
                .map(|control_group_name| {
                    let control_group = ControlGroupResolutionInput {
                        profile: "auto".into(),
                        profile_control_group: control_group_name.clone(),
                        so101_serial: None,
                        base_pose: None,
                        mirror_so101_serial: None,
                        so101_config_directory: None,
                    };
                    configured(control_group_name, &control_group, Some(*profile))
                })
                .collect(),
            ControlGroupDefinitionSource::Provisioned => {
                let poses = provisioning
                    .resolved_base_poses(None)
                    .map_err(anyhow::Error::msg)?;
                provisioning
                    .control_groups
                    .iter()
                    .map(|(name, control_group)| {
                        let name = name.as_str();
                        let base_pose = poses.get(name).copied();
                        let configured = match control_group {
                            ProvisionedControlGroup::Registered { serial, .. } => {
                                registered.build(name, serial, base_pose, directory)
                            }
                            ProvisionedControlGroup::Profile {
                                profile,
                                profile_control_group,
                                mirror_serial,
                                ..
                            } => {
                                let control_group = ControlGroupResolutionInput {
                                    profile: profile.clone(),
                                    profile_control_group: profile_control_group.clone(),
                                    so101_serial: None,
                                    base_pose,
                                    mirror_so101_serial: mirror_serial
                                        .as_ref()
                                        .map(ToString::to_string),
                                    so101_config_directory: None,
                                };
                                configured(name, &control_group, None)
                            }
                        }?;
                        ensure!(!configured.config.is_planar_base() || control_group.relative_to().is_none(),
                            "A planar base defines the chassis frame and cannot be relative_to another group");
                        Ok(configured)
                    })
                    .collect()
            }
        }
    }

    fn exclusive_resources_for(
        &self,
        name: &str,
        provisioning: &ControllerProvisioning,
        storage_id: &str,
        media_address: SocketAddr,
        control_groups: &[ConfiguredControlGroup],
    ) -> anyhow::Result<ExclusiveControllerResources> {
        profile::validate_control_group_names([storage_id])
            .context("Invalid controller storage ID")?;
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
                resources.local_adapters = control_groups
                    .iter()
                    .filter_map(|control_group| control_group.adapter_serial.as_ref())
                    .map(|serial| serial.as_str().to_ascii_lowercase())
                    .collect();
            }
            ControllerDeploymentMode::Simulator => {
                resources.simulator_control_groups = control_groups
                    .iter()
                    .map(|control_group| control_group.name.as_str().to_owned())
                    .collect();
            }
            ControllerDeploymentMode::StandIn => {}
            ControllerDeploymentMode::Remote {
                address,
                pairing_code_file,
                ..
            } => {
                resources.listener = (address.port() != 0).then_some(*address);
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
        control_groups: &mut [ConfiguredControlGroup],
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
                .simulator_control_groups
                .iter()
                .any(|control_group| resources.simulator_control_groups.contains(control_group))
            {
                Some("simulator control group name")
            } else {
                None
            };
            if let Some(resource) = conflict {
                anyhow::bail!("Controller {name} uses the same {resource} as controller {other}");
            }
        }
        if !resources.simulator_control_groups.is_empty() {
            for control_group in control_groups {
                let destination = self
                    .work_directory
                    .join(format!("{}.json", control_group.name.as_str()));
                std::fs::rename(&control_group.config_path, &destination)?;
                control_group.config_path = destination;
            }
        }
        exclusive_resources.insert(name.to_owned(), resources);
        self.publish_simulator_control_groups(&exclusive_resources)
    }

    pub(super) fn release(&self, name: &str) {
        let mut exclusive_resources = self.exclusive_resources_lock();
        if exclusive_resources.remove(name).is_some()
            && let Err(error) = self.publish_simulator_control_groups(&exclusive_resources)
        {
            tracing::warn!(%error, "Could not update the simulator control group list");
        }
    }

    // CONSTRAINT: The simulator serves one plant socket per control group in the work
    // directory, so it reads every simulator controller's control groups from one list.
    fn publish_simulator_control_groups(
        &self,
        exclusive_resources: &BTreeMap<String, ExclusiveControllerResources>,
    ) -> anyhow::Result<()> {
        let control_groups: Vec<&str> = exclusive_resources
            .values()
            .flat_map(|resources| &resources.simulator_control_groups)
            .map(String::as_str)
            .collect();
        if control_groups.is_empty() {
            return crate::serve::clear_simulator_control_groups(&self.work_directory);
        }
        crate::serve::publish_simulator_control_group_names(&self.work_directory, &control_groups)
    }

    fn deployment(
        &self,
        controller: &str,
        mode: &ControllerDeploymentMode,
        control_groups: &[ConfiguredControlGroup],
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
                tls_certificate,
                tls_key,
                pairing_code_file: _,
                pairing_issuer_credential_env,
            } => {
                let credential = controller_credential(controller)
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
                        usb_serials: control_groups
                            .iter()
                            .filter_map(|control_group| {
                                control_group.adapter_serial.as_ref().map(|serial| {
                                    (control_group.name.as_str().to_owned(), serial.to_string())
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

pub(crate) fn controller_credential(controller: &str) -> anyhow::Result<uuid::Uuid> {
    let root = std::env::var("RUA_CONTROLLER_ROOT_KEY").context("Missing controller root key")?;
    derive_controller_credential(controller, &root)
}

fn derive_controller_credential(controller: &str, root: &str) -> anyhow::Result<uuid::Uuid> {
    use hmac::{Hmac, KeyInit, Mac};

    let mut key = [0u8; 32];
    hex::decode_to_slice(root, &mut key)
        .map_err(|_| anyhow::anyhow!("Expected a 32-byte hex controller root key"))?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key)
        .map_err(|_| anyhow::anyhow!("Invalid controller root key"))?;
    if let Ok(id) = uuid::Uuid::parse_str(controller)
        && controller == id.to_string()
    {
        mac.update(b"rua/controller-credential/v1\0");
        mac.update(id.as_bytes());
    } else {
        // INVARIANT: Named IDs never alias a UUID, even for alternate UUID spellings.
        mac.update(b"rua/named-controller-credential/v1\0");
        mac.update(controller.as_bytes());
    }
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
        let first = uuid::Uuid::from_u128(1).to_string();
        let second = uuid::Uuid::from_u128(2).to_string();
        let credential = derive_controller_credential(&first, &root)?;
        assert_eq!(
            credential.to_string(),
            "3ea569b2-2e4f-4008-84fd-251edaa2791f"
        );
        assert_ne!(credential, derive_controller_credential(&second, &root)?);
        assert_ne!(
            credential,
            derive_controller_credential(&first, &"ab".repeat(32))?
        );
        assert!(derive_controller_credential(&first, "bad").is_err());
        assert_ne!(
            credential,
            derive_controller_credential("00000000000000000000000000000001", &root)?
        );
        Ok(())
    }
}
