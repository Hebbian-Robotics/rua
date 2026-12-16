use std::collections::BTreeMap;

use sha2::Digest;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use hebbian_contracts::{
    AdapterSerial, ArmBinding, ArmPart, CalibrationSnapshot, CameraBinding, CameraId, CameraName,
    CameraPart, CameraPublisher, CameraRecord, CameraRevision, Composition, ConfigurationRevision,
    GroupConfiguration, HostIdentity,
};
use hebbian_rua_server::media_status::MediaStatus;
use hebbian_rua_server::recording::SharedRecordingNotice;
use hebbian_rua_server::web::{MediaCapabilities, SharedCameraRole, SharedCameraRoom};

use crate::commands::ServeArguments;
use crate::controller_setup::ConfiguredArm;
use crate::run::{
    ApiDeployment, ControllerDeployment, ControllerGroup, Management, run_supervised,
};
use crate::serve::write_arm_config;

use super::{isolated_directory, store::Store, validate_controller_arms};

pub(super) fn start(
    deployments: Vec<ApiDeployment>,
    arguments: &ServeArguments,
    capabilities: &MediaCapabilities,
    directory: &Path,
    media_room_namespace: Option<uuid::Uuid>,
    extensions: crate::ServerExtensions,
) -> Result<()> {
    let Some(token) = std::env::var_os("RUA_MANAGEMENT_TOKEN") else {
        ensure!(
            arguments.configuration_directory.is_none()
                && std::env::var_os("RUA_CONFIGURATION_DATABASE_URL").is_none()
                && std::env::var_os("RUA_CONFIGURATION_NAMESPACE").is_none(),
            "Set RUA_MANAGEMENT_TOKEN to serve managed configurations"
        );
        return run_supervised(
            deployments,
            &arguments.http_address,
            capabilities,
            None,
            extensions,
        );
    };
    ensure!(
        token.len() >= 32 && token.as_encoded_bytes().iter().all(u8::is_ascii_graphic),
        "RUA_MANAGEMENT_TOKEN needs at least 32 bytes"
    );
    let store = Store::open(arguments.configuration_directory.as_deref())?;
    let mut groups = BTreeMap::new();
    for deployment in deployments {
        let group = &deployment.group;
        let name = group.name.clone();
        let media = &deployment.media;
        let baseline = defaults(
            &group.arms,
            media.cameras.keys().chain(media.usb_cameras.keys()),
            media.shared_cameras.keys(),
        )?;
        let initial = store.load_or_initialize(&name, baseline)?;
        groups.insert(
            name,
            ProvisionedGroup {
                deployment,
                initial,
            },
        );
    }
    import_shared_cameras(&store, &groups)?;
    let manager = Arc::new(GroupManager {
        groups,
        store,
        media_room_namespace,
        camera_media: std::sync::Mutex::default(),
        staging: tempfile::Builder::new()
            .prefix("activations-")
            .tempdir_in(directory)?,
    });
    let active = manager
        .groups
        .iter()
        .map(|(name, group)| {
            manager.build(name, &group.initial.configuration, group.initial.revision)
        })
        .collect::<Result<Vec<_>>>()?;
    // INVARIANT: The store and its runtime outlive all HTTP handlers.
    let result = run_supervised(
        active,
        &arguments.http_address,
        capabilities,
        Some(manager.clone()),
        extensions,
    );
    drop(manager);
    result
}

pub(super) fn defaults<'a>(
    arms: &[ConfiguredArm],
    cameras: impl Iterator<Item = &'a String>,
    shared: impl Iterator<Item = &'a CameraName>,
) -> Result<GroupConfiguration> {
    let mut configuration = configuration_for_arms(arms);
    for camera in cameras {
        configuration.cameras.insert(
            camera.clone().try_into()?,
            CameraBinding {
                port: None,
                placement: None,
            },
        );
    }
    for camera in shared {
        configuration.cameras.insert(
            camera.clone(),
            CameraBinding {
                port: None,
                placement: None,
            },
        );
    }
    configuration.validate().map_err(anyhow::Error::msg)?;
    Ok(configuration)
}

fn configuration_for_arms(arms: &[ConfiguredArm]) -> GroupConfiguration {
    GroupConfiguration {
        host: None,
        parked: false,
        arms: arms
            .iter()
            .map(|arm| {
                let device = arm.name.as_str().to_owned();
                (
                    device.clone(),
                    ArmBinding {
                        device,
                        base_pose: arm.config.base_pose,
                    },
                )
            })
            .collect(),
        cameras: BTreeMap::new(),
    }
}

struct ProvisionedGroup {
    deployment: ApiDeployment,
    initial: ConfigurationRevision,
}

struct GroupManager {
    groups: BTreeMap<String, ProvisionedGroup>,
    store: Store,
    media_room_namespace: Option<uuid::Uuid>,
    // INVARIANT: One room and one recording notice per camera for the life of the
    // server, so every controller that shares a camera joins the same room.
    camera_media: std::sync::Mutex<BTreeMap<CameraName, (String, SharedRecordingNotice)>>,
    staging: tempfile::TempDir,
}

impl GroupManager {
    fn composition(
        &self,
        group: &str,
        deployment: &ControllerDeployment,
        arms: &[ConfiguredArm],
        configuration: &GroupConfiguration,
        media: &crate::media::MediaPlan,
    ) -> Result<Composition> {
        let host = match deployment {
            ControllerDeployment::Local(super::PlantSelection::ConfiguredHardware) => {
                crate::host_identity::local_host()
            }
            ControllerDeployment::Local(super::PlantSelection::Simulator { .. }) => {
                HostIdentity::Simulated
            }
            ControllerDeployment::Local(super::PlantSelection::NoPhysicsStandIn { .. }) => {
                HostIdentity::StandIn
            }
            // WHY: Only the remote controller can read its board. Until it reports
            // one, the robot keeps the host it last reported.
            ControllerDeployment::Remote(remote) => {
                let reported = remote.reported_board.borrow().clone();
                match reported {
                    Some(serial) => HostIdentity::Board { serial },
                    None => self
                        .store
                        .current_robot(group)?
                        .and_then(|robot| robot.composition)
                        .map_or(HostIdentity::Unidentified, |composition| composition.host),
                }
            }
        };
        let arms = arms
            .iter()
            .map(|arm| {
                let calibration = arm.config.backend.as_ref().map(|backend| {
                    // WHY: The port path changes when a cable is replugged; it is
                    // not part of how the arm is calibrated.
                    let mut settings = backend.settings.clone();
                    if let Some(settings) = settings.as_object_mut() {
                        settings.remove("ports");
                    }
                    let sha256 = hex::encode(sha2::Sha256::digest(settings.to_string()));
                    CalibrationSnapshot {
                        sha256,
                        content: settings,
                    }
                });
                (
                    arm.name.as_str().to_owned(),
                    ArmPart {
                        adapter_serial: arm.adapter_serial.clone(),
                        base_pose: arm.config.base_pose,
                        calibration,
                    },
                )
            })
            .collect();
        let registered = self.store.list_cameras()?;
        let registered_id = |name: &CameraName| {
            registered
                .iter()
                .find(|camera| &camera.camera.name == name)
                .map(|camera| camera.id.clone())
        };
        let mut cameras: BTreeMap<CameraName, CameraPart> = configuration
            .cameras
            .iter()
            .map(|(name, binding)| {
                (
                    name.clone(),
                    CameraPart {
                        camera: registered_id(name),
                        port: binding.port.clone(),
                        placement: binding.placement.clone(),
                    },
                )
            })
            .collect();
        for (name, shared) in &media.shared_cameras {
            // WHY: A robot is composed of the cameras its users see, not the feeds
            // it only supplies to others.
            if shared.role.watches() {
                cameras.entry(name.clone()).or_insert_with(|| CameraPart {
                    camera: registered_id(name),
                    port: None,
                    placement: None,
                });
            }
        }
        Ok(Composition {
            host,
            arms,
            cameras,
        })
    }

    // INVARIANT: A controller publishes the cameras it is the current publisher of,
    // and, unless parked, watches the cameras linked to its robot.
    fn registered_cameras(
        &self,
        group: &str,
        configuration: &GroupConfiguration,
        registered: &[CameraRevision],
    ) -> BTreeMap<CameraName, SharedCameraRoom> {
        let mut media = self
            .camera_media
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registered
            .iter()
            .filter_map(|revision| {
                let camera = &revision.camera;
                let publishes = camera
                    .publisher
                    .as_ref()
                    .is_some_and(|publisher| publisher.controller() == group);
                let watches = !configuration.parked && camera.robots.contains(group);
                SharedCameraRole::new(publishes, watches).map(|role| {
                    let (room, recording_notice) = media
                        .entry(camera.name.clone())
                        .or_insert_with(|| {
                            (
                                super::camera_room(self.media_room_namespace, camera.name.as_str()),
                                SharedRecordingNotice::default(),
                            )
                        })
                        .clone();
                    (
                        camera.name.clone(),
                        SharedCameraRoom {
                            room,
                            role,
                            recording_notice,
                        },
                    )
                })
            })
            .collect()
    }
}

// WHY: Cameras used to be declared in server.json as shared_cameras. Register
// each once, the first time this server starts with an empty registry, so
// existing rooms, track names and grants carry over.
fn import_shared_cameras(store: &Store, groups: &BTreeMap<String, ProvisionedGroup>) -> Result<()> {
    let mut cameras: BTreeMap<CameraName, CameraRecord> = BTreeMap::new();
    for (group, provisioned) in groups {
        for (name, shared) in &provisioned.deployment.media.shared_cameras {
            let camera = cameras.entry(name.clone()).or_insert_with(|| CameraRecord {
                name: name.clone(),
                publisher: None,
                robots: std::collections::BTreeSet::new(),
            });
            if shared.role.publishes() {
                let port = provisioned
                    .initial
                    .configuration
                    .cameras
                    .get(name)
                    .and_then(|binding| binding.port.clone());
                camera.publisher = Some(match port {
                    Some(port) => CameraPublisher::Usb {
                        controller: group.clone(),
                        port,
                    },
                    None => CameraPublisher::External {
                        controller: group.clone(),
                    },
                });
            }
            // INVARIANT: Import keeps exactly the viewing access each robot had. A
            // publisher always watched its feed; a viewer watched it only while its
            // saved configuration selected the camera.
            if shared.role.publishes()
                || provisioned.initial.configuration.cameras.contains_key(name)
            {
                camera.robots.insert(group.clone());
            }
        }
    }
    let imported = cameras
        .into_iter()
        .map(|(name, camera)| {
            // INVARIANT: The same camera name always imports to the same ID.
            let id = CameraId::try_from(
                uuid::Uuid::new_v5(&IMPORTED_CAMERA_NAMESPACE, name.as_str().as_bytes())
                    .to_string(),
            )
            .map_err(anyhow::Error::msg)?;
            Ok(CameraRevision {
                id,
                revision: 1,
                camera,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    store.import_cameras(&imported)
}

const IMPORTED_CAMERA_NAMESPACE: uuid::Uuid = uuid::uuid!("0d9a4a8e-63b0-4c5e-9d0e-2f0a3b1c7d55");

impl Management for GroupManager {
    fn initial(&self, group: &str) -> Result<ConfigurationRevision> {
        Ok(self
            .groups
            .get(group)
            .context("Unprovisioned controller")?
            .initial
            .clone())
    }

    fn read(&self, group: &str) -> Result<ConfigurationRevision> {
        ensure!(self.groups.contains_key(group), "Unprovisioned controller");
        self.store.read(group)
    }

    fn provisioned_arms(&self, group: &str) -> Vec<String> {
        self.groups
            .get(group)
            .into_iter()
            .flat_map(|source| &source.deployment.group.arms)
            .map(|arm| arm.name.as_str().to_owned())
            .collect()
    }

    fn build(
        &self,
        group: &str,
        configuration: &GroupConfiguration,
        revision: u64,
    ) -> Result<ApiDeployment> {
        configuration.validate().map_err(anyhow::Error::msg)?;
        let provisioned = self.groups.get(group).context("Unprovisioned controller")?;
        ensure!(
            configuration.host == provisioned.initial.configuration.host,
            "A host change requires an administrative handoff"
        );
        let template = &provisioned.deployment;
        let source = &template.group;
        ensure!(
            configuration
                .arms
                .keys()
                .all(|name| source.arms.iter().any(|arm| arm.name.as_str() == name)),
            "Access is limited to this controller's provisioned arms"
        );

        // WHY: A candidate is validated before the old controller stops. Never overwrite
        // its launch files, even when two plans propose different values for a revision.
        let directory = isolated_directory(self.staging.path(), group)?;
        let activation_directory = tempfile::Builder::new()
            .prefix(&format!("{revision}-"))
            .tempdir_in(directory)?;
        let directory = activation_directory.path();
        let mut deployment = source.deployment.clone();
        if let ControllerDeployment::Remote(remote) = &mut deployment {
            remote
                .usb_serials
                .retain(|name, _| configuration.arms.contains_key(name));
        }
        let mut arms = Vec::new();
        for arm in &source.arms {
            let name = arm.name.as_str();
            let Some(binding) = configuration.arms.get(name) else {
                continue;
            };
            let mut input = arm.config.clone().into_input();
            if let Some(pose) = binding.base_pose {
                input.base_pose = Some(pose);
            }
            if source.arms.len() > 1 && configuration.arms.len() == 1 {
                input.trace_directory = Path::new(&input.trace_directory)
                    .join(name)
                    .to_string_lossy()
                    .into_owned();
            }
            let uses_hardware = matches!(
                &deployment,
                ControllerDeployment::Local(super::PlantSelection::ConfiguredHardware)
            );
            let mut configured = write_arm_config(name, directory, input, uses_hardware)?;
            configured.adapter_serial = match &deployment {
                ControllerDeployment::Remote(remote) => remote
                    .usb_serials
                    .get(name)
                    .cloned()
                    .map(AdapterSerial::try_from)
                    .transpose()
                    .map_err(anyhow::Error::msg)?,
                ControllerDeployment::Local(_) => arm.adapter_serial.clone(),
            };
            arms.push(configured);
        }
        validate_controller_arms(group, &arms)?;
        let mut media = template.media.clone();
        let mut web = template.web.clone();
        web.media_status = MediaStatus::default();
        let registered = self.store.list_cameras()?;
        if registered.is_empty() {
            // WHY: Publisher ownership is provisioned independently of viewer assignment.
            media.shared_cameras.retain(|name, camera| {
                camera.role.publishes()
                    || (!configuration.parked && configuration.cameras.contains_key(name))
            });
        } else {
            media.shared_cameras = self.registered_cameras(group, configuration, &registered);
        }
        web.shared_cameras.clone_from(&media.shared_cameras);
        media.cameras.retain(|name, _| {
            !configuration.parked && configuration.cameras.contains_key(name.as_str())
        });
        media.usb_cameras.retain(|name, _| {
            !configuration.parked && configuration.cameras.contains_key(name.as_str())
        });
        // WHY: A parked controller runs no robot, so parking never mints one.
        let composition = if configuration.parked {
            None
        } else {
            Some(self.composition(group, &deployment, &arms, configuration, &media)?)
        };
        Ok(ApiDeployment {
            composition,
            activation_directory: Some(Arc::new(activation_directory)),
            storage_id: template.storage_id.clone(),
            group: ControllerGroup {
                name: group.to_owned(),
                arms,
                deployment,
            },
            web,
            media,
        })
    }

    fn commit(
        &self,
        group: &str,
        expected: u64,
        configuration: &GroupConfiguration,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        ensure!(self.groups.contains_key(group), "Unprovisioned controller");
        self.store
            .commit(group, expected, configuration, operator_proof)
    }

    fn verify(
        &self,
        group: &str,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        ensure!(self.groups.contains_key(group), "Unprovisioned controller");
        self.store.verify(group, expected, operator_proof)
    }

    fn list_cameras(&self) -> Result<Vec<hebbian_contracts::CameraRevision>> {
        self.store.list_cameras()
    }

    fn read_camera(
        &self,
        id: &hebbian_contracts::CameraId,
    ) -> Result<hebbian_contracts::CameraRevision> {
        self.store.read_camera(id)
    }

    fn read_camera_revision(
        &self,
        id: &hebbian_contracts::CameraId,
        revision: u64,
    ) -> Result<hebbian_contracts::CameraRevision> {
        self.store.read_camera_revision(id, revision)
    }

    fn commit_camera(
        &self,
        id: &hebbian_contracts::CameraId,
        expected: u64,
        camera: &hebbian_contracts::CameraRecord,
        operator_proof: Option<&str>,
    ) -> Result<hebbian_contracts::CameraRevision> {
        // INVARIANT: A USB camera is captured by its publishing controller's media
        // companion, which captures only the inputs provisioned for it by name.
        // The port is the approved alias recorded for host evidence.
        let publishable = match &camera.publisher {
            None => true,
            Some(publisher) => self
                .groups
                .get(publisher.controller())
                .is_some_and(|group| {
                    let media = &group.deployment.media;
                    match publisher {
                        CameraPublisher::Usb { .. } => {
                            media.cameras.contains_key(camera.name.as_str())
                                || media.usb_cameras.contains_key(camera.name.as_str())
                        }
                        CameraPublisher::External { .. } => true,
                    }
                }),
        };
        ensure!(
            publishable
                && camera
                    .robots
                    .iter()
                    .all(|robot| self.groups.contains_key(robot)),
            super::store::ConfigurationDenial::InvalidBinding
        );
        self.store
            .commit_camera(id, expected, camera, operator_proof)
    }

    fn record_robot(
        &self,
        group: &str,
        composition: &Composition,
    ) -> Result<hebbian_contracts::RobotRecord> {
        ensure!(self.groups.contains_key(group), "Unprovisioned controller");
        self.store.record_robot(group, composition)
    }

    fn read_robot(
        &self,
        id: &hebbian_contracts::RobotId,
    ) -> Result<Option<hebbian_contracts::RobotRecord>> {
        self.store.read_robot(id)
    }
}
