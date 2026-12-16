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
    mut registered_arms: BTreeMap<String, super::RegisteredArms>,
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
                registered: registered_arms.remove(&deployment.group.name),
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
                (
                    arm.name.as_str().to_owned(),
                    ArmBinding {
                        serial: arm.adapter_serial.clone(),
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
    registered: Option<super::RegisteredArms>,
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
                let calibration = arm
                    .config
                    .backend
                    .as_ref()
                    .and_then(|backend| calibration_snapshot(&backend.settings));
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
        // INVARIANT: A registered camera is part of the robot only while the robot
        // watches it; a saved selection alone does not keep it.
        let watches = |name: &CameraName| {
            media
                .shared_cameras
                .get(name)
                .is_some_and(|shared| shared.role.watches())
        };
        let mut cameras: BTreeMap<CameraName, CameraPart> = configuration
            .cameras
            .iter()
            .filter(|(name, _)| registered_id(name).is_none() || watches(name))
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

// INVARIANT: The snapshot holds only what calibrating an arm sets: each motor's
// ID, direction, joint offset and encoder homing and range. Gains, limits, the
// gripper's force and the port are runtime settings. Any change to what this
// keeps, or how it is serialized, mints a new robot for every arm in the fleet.
fn calibration_snapshot(settings: &serde_json::Value) -> Option<CalibrationSnapshot> {
    let motor = |motor: &serde_json::Value| {
        let calibration = motor.get("calibration")?;
        Some(serde_json::json!({
            "id": motor.get("id")?,
            "sign": motor.get("sign")?,
            "offset_radians": motor.get("offset_radians")?,
            "homing_offset": calibration.get("homing_offset")?,
            "range_min": calibration.get("range_min")?,
            "range_max": calibration.get("range_max")?,
        }))
    };
    let mut motors = settings
        .get("joints")?
        .as_array()?
        .iter()
        .map(motor)
        .collect::<Option<Vec<_>>>()?;
    if let Some(gripper) = settings
        .get("gripper")
        .and_then(|gripper| gripper.get("motor"))
    {
        motors.push(motor(gripper)?);
    }
    let content = serde_json::json!({ "motors": motors });
    Some(CalibrationSnapshot {
        sha256: hex::encode(sha2::Sha256::digest(content.to_string())),
        content,
    })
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

impl GroupManager {
    fn arms(
        provisioned: &ProvisionedGroup,
        configuration: &GroupConfiguration,
        deployment: &mut ControllerDeployment,
        directory: &Path,
    ) -> Result<Vec<ConfiguredArm>> {
        let source = &provisioned.deployment.group;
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
            configured.adapter_serial = match &*deployment {
                ControllerDeployment::Remote(remote) => remote
                    .usb_serials
                    .get(name)
                    .cloned()
                    .map(AdapterSerial::try_from)
                    .transpose()
                    .map_err(anyhow::Error::msg)?,
                ControllerDeployment::Local(_) => arm.adapter_serial.clone(),
            };
            // INVARIANT: A provisioned arm keeps the adapter it was provisioned
            // with, whether the server or a remote assignment names it.
            ensure!(
                binding.serial.is_none() || binding.serial == configured.adapter_serial,
                "Arm {name} is provisioned with a different adapter. Give the new arm a new name."
            );
            arms.push(configured);
        }
        // WHY: Any other arm is a registered one, built from the registry by
        // its serial, so swapping physical arms is a configuration edit.
        for (name, binding) in &configuration.arms {
            if source.arms.iter().any(|arm| arm.name.as_str() == name) {
                continue;
            }
            let serial = binding.serial.as_ref().with_context(|| {
                format!("Arm {name} is not provisioned here. Name its adapter serial.")
            })?;
            let registered = provisioned
                .registered
                .as_ref()
                .context("Registered arms need a hardware or remote controller")?;
            arms.push(registered.build(name, serial, binding.base_pose, directory)?);
            if let ControllerDeployment::Remote(remote) = deployment {
                remote.usb_serials.insert(name.clone(), serial.to_string());
            }
        }
        // INVARIANT: One adapter drives one arm, including adapters a
        // provisioned arm holds without naming them in the configuration.
        let mut adapters = std::collections::BTreeSet::new();
        for arm in &arms {
            if let Some(serial) = &arm.adapter_serial {
                ensure!(
                    adapters.insert(serial.as_str().to_ascii_lowercase()),
                    "Adapter {serial} is assigned to more than one arm"
                );
            }
        }
        Ok(arms)
    }
}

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
        let arms = Self::arms(provisioned, configuration, &mut deployment, directory)?;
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
        adopt: Option<&hebbian_contracts::RobotId>,
    ) -> Result<hebbian_contracts::RobotRecord> {
        ensure!(self.groups.contains_key(group), "Unprovisioned controller");
        self.store.record_robot(group, composition, adopt)
    }

    fn read_robot(
        &self,
        id: &hebbian_contracts::RobotId,
    ) -> Result<Option<hebbian_contracts::RobotRecord>> {
        self.store.read_robot(id)
    }

    fn list_robots(&self) -> Result<Vec<hebbian_contracts::RobotRecord>> {
        self.store.list_robots()
    }

    fn record_correction(
        &self,
        request: hebbian_contracts::RobotCorrectionRequest,
    ) -> Result<hebbian_contracts::RecordedRobotCorrection> {
        self.store.record_correction(request)
    }

    fn list_corrections(&self) -> Result<Vec<hebbian_contracts::RecordedRobotCorrection>> {
        self.store.list_corrections()
    }
}

#[cfg(test)]
#[test]
fn recalibrating_changes_the_snapshot_but_runtime_limits_do_not() {
    let settings = |homing_offset: i64, max_temperature: f64, port: &str| {
        let motor = |id: u8| {
            serde_json::json!({
                "id": id, "sign": -1, "offset_radians": 0.5,
                "calibration": {"homing_offset": homing_offset, "range_min": 10, "range_max": 4000},
                "expected_gains": {"p": 16, "i": 0, "d": 32}
            })
        };
        serde_json::json!({
            "port": port,
            "joints": [motor(1), motor(2)],
            "gripper": {"motor": motor(6), "force_fraction": 0.4},
            "max_temperature_celsius": max_temperature
        })
    };
    let snapshot = |value| calibration_snapshot(&value).map(|snapshot| snapshot.sha256);
    let applied = snapshot(settings(100, 60.0, "/dev/ttyACM0"));
    assert!(applied.is_some());
    assert_eq!(snapshot(settings(100, 70.0, "/dev/ttyACM1")), applied);
    assert_ne!(snapshot(settings(140, 60.0, "/dev/ttyACM0")), applied);
    assert_eq!(snapshot(serde_json::json!({"simulated": true})), None);
}
