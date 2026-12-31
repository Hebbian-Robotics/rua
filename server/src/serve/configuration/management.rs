use std::collections::BTreeMap;

use sha2::Digest;
use std::path::Path;
use std::sync::Arc;

use crate::controller_connection::PlantSelection;
use anyhow::{Context, Result, ensure};
use hebbian_contracts::{
    AdapterSerial, ArmPart, CalibrationSnapshot, CameraBinding, CameraName, CameraPart,
    CameraPublisher, CameraRevision, Composition, ConfigurationRevision, ControlGroupBinding,
    ControllerFleet, ControllerProvisioning, ControllerProvisioningRevision, GroupConfiguration,
    HostIdentity, Identifier,
};
use hebbian_rua_server::media_status::MediaStatus;
use hebbian_rua_server::recording::SharedRecordingNotice;
use hebbian_rua_server::web::{MediaCapabilities, SharedCameraRole, SharedCameraRoom};

use crate::commands::ServeArguments;
use crate::controller_setup::ConfiguredControlGroup;
use crate::run::{
    Admission, ApiDeployment, ControllerDeployment, ControllerGroup, ControllerSource, Management,
    run_supervised,
};
use crate::serve::write_control_group_config;

use super::control_groups::validate_controller_members;
use super::provisioner::isolated_directory;
use super::store::Store;

#[allow(clippy::too_many_arguments)]
pub(super) fn start(
    store: Store,
    provisioner: super::Provisioner,
    token: &std::ffi::OsStr,
    enrollment: Option<crate::run::enrollment::EnrollmentPool>,
    arguments: &ServeArguments,
    capabilities: &MediaCapabilities,
    directory: &Path,
    media_room_namespace: Option<uuid::Uuid>,
    extensions: crate::ServerExtensions,
) -> Result<()> {
    ensure!(
        token.len() >= 32 && token.as_encoded_bytes().iter().all(u8::is_ascii_graphic),
        "RUA_MANAGEMENT_TOKEN needs at least 32 bytes"
    );
    if let Some(pool) = &enrollment {
        for slot in &pool.slots {
            let preview = slot.provisioning("enrollment-preview")?;
            let groups = provisioner.preview_control_groups_without_claiming_resources(
                "enrollment-preview",
                &preview,
            )?;
            ensure!(
                groups.iter().all(|group| group.config.backend.is_none()),
                "Experimental enrollment accepts only stand-in profiles"
            );
        }
    }
    let manager = Arc::new(GroupManager {
        enrollment,
        groups: std::sync::RwLock::default(),
        store,
        provisioner,
        media_room_namespace,
        capabilities: capabilities.clone(),
        publisher_changes: std::sync::Mutex::default(),
        camera_media: std::sync::Mutex::default(),
        staging: tempfile::Builder::new()
            .prefix("activations-")
            .tempdir_in(directory)?,
    });
    // INVARIANT: The store and its runtime outlive all HTTP handlers.
    let result = run_supervised(
        manager.clone(),
        &arguments.http_address,
        capabilities,
        Some(manager.clone()),
        manager.store.database(),
        extensions,
    );
    drop(manager);
    result
}

pub(super) fn defaults<'a>(
    control_groups: &[ConfiguredControlGroup],
    cameras: impl Iterator<Item = &'a String>,
) -> Result<GroupConfiguration> {
    let mut configuration = configuration_for_control_groups(control_groups);
    for camera in cameras {
        configuration.cameras.insert(
            camera.clone().try_into()?,
            CameraBinding {
                port: None,
                placement: None,
            },
        );
    }
    configuration.validate().map_err(anyhow::Error::msg)?;
    Ok(configuration)
}

fn configuration_for_control_groups(
    control_groups: &[ConfiguredControlGroup],
) -> GroupConfiguration {
    GroupConfiguration {
        host: None,
        control_groups: control_groups
            .iter()
            .map(|control_group| {
                (
                    control_group.name.as_str().to_owned(),
                    ControlGroupBinding {
                        serial: control_group.adapter_serial.clone(),
                        base_pose: control_group.config.base_pose,
                    },
                )
            })
            .collect(),
        cameras: BTreeMap::new(),
    }
}

struct ProvisionedGroup {
    provisioning: ControllerProvisioning,
    deployment: ApiDeployment,
    group_builder: super::control_groups::ControlGroupBuilder,
    initial: ConfigurationRevision,
}

struct GroupManager {
    enrollment: Option<crate::run::enrollment::EnrollmentPool>,
    // WHY: Controllers are admitted and released while the server runs.
    groups: std::sync::RwLock<BTreeMap<String, ProvisionedGroup>>,
    store: Store,
    provisioner: super::Provisioner,
    media_room_namespace: Option<uuid::Uuid>,
    // SAFETY: An old publisher cannot finish minting a token after its revocation cutoff.
    publisher_changes: std::sync::Mutex<()>,
    // INVARIANT: One room and one recording notice per camera for the life of the
    // server, so every controller that shares a camera joins the same room.
    capabilities: MediaCapabilities,
    camera_media: std::sync::Mutex<BTreeMap<String, (String, SharedRecordingNotice)>>,
    staging: tempfile::TempDir,
}

impl GroupManager {
    fn composition(
        &self,
        group: &str,
        deployment: &ControllerDeployment,
        control_groups: &[ConfiguredControlGroup],
        configuration: &GroupConfiguration,
        media: &crate::media::MediaPlan,
    ) -> Result<Composition> {
        let host = match deployment {
            ControllerDeployment::Local {
                plant: PlantSelection::ConfiguredHardware,
                ..
            } => crate::host_identity::local_host(),
            ControllerDeployment::Local {
                plant: PlantSelection::Simulator { .. },
                ..
            } => HostIdentity::Simulated,
            ControllerDeployment::Local {
                plant: PlantSelection::NoPhysicsStandIn,
                ..
            } => HostIdentity::StandIn,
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
        let control_groups = control_groups
            .iter()
            .map(|control_group| {
                let calibration = control_group
                    .config
                    .backend
                    .as_ref()
                    .and_then(|backend| calibration_snapshot(&backend.settings));
                (
                    control_group.name.as_str().to_owned(),
                    ArmPart {
                        adapter_serial: control_group.adapter_serial.clone(),
                        base_pose: control_group.config.base_pose,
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
            arms: control_groups,
            cameras,
        })
    }

    fn camera_channel(&self, revision: &CameraRevision) -> Result<(String, SharedRecordingNotice)> {
        // INVARIANT: Reusing a name must never restore access to a previous publisher token.
        let key = match revision.camera.publisher {
            Some(CameraPublisher::Standalone) => {
                // INVARIANT: Viewer-only changes keep the room. Stop at the first assignment
                // boundary, even when an older assignment used the same name.
                let mut assignment = revision.revision;
                while assignment > 1 {
                    let previous = self
                        .store
                        .read_camera_revision(&revision.id, assignment - 1)?;
                    if previous.camera.publisher != revision.camera.publisher
                        || previous.camera.name != revision.camera.name
                    {
                        break;
                    }
                    assignment -= 1;
                }
                format!("standalone/{}/{}", revision.id.as_str(), assignment)
            }
            _ => revision.camera.name.as_str().to_owned(),
        };
        let mut media = self
            .camera_media
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(media
            .entry(key.clone())
            .or_insert_with(|| {
                (
                    super::provisioner::camera_room(self.media_room_namespace, &key),
                    SharedRecordingNotice::default(),
                )
            })
            .clone())
    }

    // INVARIANT: A controller publishes the cameras it is the current publisher of,
    // and watches the cameras linked to its robot.
    fn registered_cameras(
        &self,
        group: &str,
        registered: &[CameraRevision],
    ) -> Result<BTreeMap<CameraName, SharedCameraRoom>> {
        registered
            .iter()
            .filter_map(|revision| {
                let camera = &revision.camera;
                let publishes = camera
                    .publisher
                    .as_ref()
                    .and_then(CameraPublisher::controller)
                    == Some(group);
                let watches = camera.robots.contains(group);
                SharedCameraRole::new(publishes, watches).map(|role| {
                    let (room, recording_notice) = self.camera_channel(revision)?;
                    Ok((
                        camera.name.clone(),
                        SharedCameraRoom {
                            room,
                            role,
                            recording_notice,
                        },
                    ))
                })
            })
            .collect()
    }
}

// INVARIANT: The snapshot holds only what calibrating an arm sets: each motor's
// ID, direction, joint offset and encoder homing and range. Gains, limits, the
// gripper's force and the port are runtime settings. Any change to what this
// keeps, or how it is serialized, mints a new robot for every calibrated arm in the fleet.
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

impl GroupManager {
    fn control_groups(
        provisioned: &ProvisionedGroup,
        configuration: &GroupConfiguration,
        deployment: &mut ControllerDeployment,
        directory: &Path,
    ) -> Result<Vec<ConfiguredControlGroup>> {
        let source = &provisioned.deployment.group;
        let poses = provisioned
            .provisioning
            .resolved_base_poses(Some(configuration))
            .map_err(anyhow::Error::msg)?;
        let mut control_groups = Vec::new();
        for control_group in &source.control_groups {
            let name = control_group.name.as_str();
            let Some(binding) = configuration.control_groups.get(name) else {
                // ROBOT-SAFETY: Omitting the carrier would silently turn chassis targets
                // into world targets for the remaining groups.
                ensure!(
                    !control_group.config.is_planar_base(),
                    "The mobile base {name} must remain on this controller"
                );
                continue;
            };
            let mut input = control_group.config.clone().into_input();
            if let Some(&pose) = poses.get(name) {
                input.base_pose = Some(pose);
            }
            if source.control_groups.len() > 1 && configuration.control_groups.len() == 1 {
                input.trace_directory = Path::new(&input.trace_directory)
                    .join(name)
                    .to_string_lossy()
                    .into_owned();
            }
            let mut configured = write_control_group_config(name, directory, input)?;
            configured.adapter_serial = match &*deployment {
                ControllerDeployment::Remote(remote) => remote
                    .usb_serials
                    .get(name)
                    .cloned()
                    .map(AdapterSerial::try_from)
                    .transpose()
                    .map_err(anyhow::Error::msg)?,
                ControllerDeployment::Local { .. } => control_group.adapter_serial.clone(),
            };
            // INVARIANT: A provisioned control group keeps the adapter it was provisioned
            // with, whether the server or a remote assignment names it.
            ensure!(
                binding.serial.is_none() || binding.serial == configured.adapter_serial,
                "Control group {name} is provisioned with a different adapter. Give the new control group a new name."
            );
            control_groups.push(configured);
        }
        // WHY: Any other control group is a registered one, built from the registry by
        // its serial, so swapping physical arms is a configuration edit.
        for (name, binding) in &configuration.control_groups {
            if source
                .control_groups
                .iter()
                .any(|control_group| control_group.name.as_str() == name)
            {
                continue;
            }
            let serial = binding.serial.as_ref().with_context(|| {
                format!("Control group {name} is not provisioned here. Name its adapter serial.")
            })?;
            control_groups.push(provisioned.group_builder.build_registered(
                name,
                serial,
                binding.base_pose,
                directory,
            )?);
            if let ControllerDeployment::Remote(remote) = deployment {
                remote.usb_serials.insert(name.clone(), serial.to_string());
            }
        }
        Ok(control_groups)
    }
}

impl GroupManager {
    fn groups(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, ProvisionedGroup>> {
        self.groups
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn groups_mut(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<String, ProvisionedGroup>> {
        self.groups
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn provisioned(&self, group: &str) -> bool {
        self.groups().contains_key(group)
    }
}

impl ControllerSource for GroupManager {
    fn fleet(&self) -> Result<ControllerFleet> {
        self.store.list_controllers()
    }

    // WHY: A controller's group configuration outlives its provisioning, so a
    // controller that is replaced or restarted keeps the control groups operators chose.
    fn admit(&self, controller: &str, provisioning: &ControllerProvisioning) -> Result<Admission> {
        let template = self.provisioner.template(
            controller,
            provisioning,
            &super::ControlGroupDefinitionSource::Provisioned,
        )?;
        let media = &template.deployment.media;
        let mut baseline = defaults(
            &template.deployment.group.control_groups,
            media.cameras.keys().chain(media.usb_cameras.keys()),
        )?;
        // WHY: A saved absolute pose would pin a mount to its original placement
        // when an operator moves the root or edits the provisioning record.
        for (child, group) in &provisioning.control_groups {
            if let Some(parent) = group.relative_to() {
                for name in [parent, child] {
                    if let Some(binding) = baseline.control_groups.get_mut(name.as_str()) {
                        binding.base_pose = None;
                    }
                }
            }
        }
        let initial = self.store.load_or_initialize(controller, &baseline)?;
        self.groups_mut().insert(
            controller.to_owned(),
            ProvisionedGroup {
                provisioning: provisioning.clone(),
                deployment: template.deployment,
                group_builder: template.group_builder,
                initial: initial.clone(),
            },
        );
        match self.build(controller, &initial.configuration, initial.revision) {
            Ok(deployment) => Ok(Admission {
                deployment,
                revision: Some(initial),
            }),
            Err(error) => {
                self.groups_mut().remove(controller);
                Err(error)
            }
        }
    }

    fn release(&self, controller: &str) {
        self.groups_mut().remove(controller);
        self.provisioner.release(controller);
    }
}

impl Management for GroupManager {
    fn enrollment(&self) -> Option<&crate::run::enrollment::EnrollmentPool> {
        self.enrollment.as_ref()
    }

    fn list_controllers(&self) -> Result<ControllerFleet> {
        self.store.list_controllers()
    }

    fn read_controller(
        &self,
        controller: &Identifier,
    ) -> Result<Option<ControllerProvisioningRevision>> {
        self.store.read_controller(controller)
    }

    fn commit_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        provisioning: &ControllerProvisioning,
        operator_proof: Option<&str>,
    ) -> Result<ControllerProvisioningRevision> {
        self.store
            .commit_controller(controller, expected, provisioning, operator_proof)
    }

    fn retire_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ControllerProvisioningRevision> {
        self.store
            .retire_controller(controller, expected, operator_proof)
    }

    fn read(&self, group: &str) -> Result<ConfigurationRevision> {
        ensure!(self.provisioned(group), "Unprovisioned controller");
        self.store.read(group)
    }

    fn provisioned_control_groups(&self, group: &str) -> Vec<String> {
        self.groups()
            .get(group)
            .into_iter()
            .flat_map(|source| &source.deployment.group.control_groups)
            .map(|control_group| control_group.name.as_str().to_owned())
            .collect()
    }

    fn build(
        &self,
        group: &str,
        configuration: &GroupConfiguration,
        revision: u64,
    ) -> Result<ApiDeployment> {
        configuration.validate().map_err(anyhow::Error::msg)?;
        let groups = self.groups();
        let provisioned = groups.get(group).context("Unprovisioned controller")?;
        ensure!(
            configuration.host == provisioned.initial.configuration.host,
            "A host change requires an administrative handoff"
        );
        let template = &provisioned.deployment;
        let source = &template.group;

        // WHY: A candidate is validated while the current assignment is live. Never overwrite
        // its configuration files, even when two plans propose different values for a revision.
        let directory = isolated_directory(self.staging.path(), group)?;
        let activation_directory = tempfile::Builder::new()
            .prefix(&format!("{revision}-"))
            .tempdir_in(directory)?;
        let directory = activation_directory.path();
        let mut deployment = source.deployment.clone();
        if let ControllerDeployment::Remote(remote) = &mut deployment {
            remote
                .usb_serials
                .retain(|name, _| configuration.control_groups.contains_key(name));
        }
        let control_groups =
            Self::control_groups(provisioned, configuration, &mut deployment, directory)?;
        validate_controller_members(group, &provisioned.group_builder.plant, &control_groups)?;
        let mut media = template.media.clone();
        let mut web = template.web.clone();
        web.media_status = MediaStatus::default();
        let registered = self.store.list_cameras()?;
        if registered.is_empty() {
            // WHY: Publisher ownership is provisioned independently of viewer assignment.
            media.shared_cameras.retain(|name, camera| {
                camera.role.publishes() || configuration.cameras.contains_key(name)
            });
        } else {
            media.shared_cameras = self.registered_cameras(group, &registered)?;
        }
        web.shared_cameras.clone_from(&media.shared_cameras);
        media
            .cameras
            .retain(|name, _| configuration.cameras.contains_key(name.as_str()));
        media
            .usb_cameras
            .retain(|name, _| configuration.cameras.contains_key(name.as_str()));
        let composition =
            Some(self.composition(group, &deployment, &control_groups, configuration, &media)?);
        Ok(ApiDeployment {
            composition,
            activation_directory: Some(Arc::new(activation_directory)),
            storage_id: template.storage_id.clone(),
            group: ControllerGroup {
                name: group.to_owned(),
                control_groups,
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
        ensure!(self.provisioned(group), "Unprovisioned controller");
        self.store
            .commit(group, expected, configuration, operator_proof)
    }

    fn verify(
        &self,
        group: &str,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        ensure!(self.provisioned(group), "Unprovisioned controller");
        self.store.verify(group, expected, operator_proof)
    }

    fn standalone_camera_access(
        &self,
        id: &hebbian_contracts::CameraId,
        name: &CameraName,
        expected: Option<u64>,
    ) -> Result<hebbian_contracts::RoomAccess> {
        let _guard = self
            .publisher_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let revision = self.store.read_camera(id)?;
        ensure!(
            expected.is_none_or(|value| value == revision.revision),
            super::store::ConfigurationDenial::Stale
        );
        ensure!(
            revision.camera.publisher == Some(CameraPublisher::Standalone)
                && revision.camera.name == *name,
            super::store::ConfigurationDenial::InvalidBinding
        );
        let MediaCapabilities::LiveKit { credentials, .. } = &self.capabilities else {
            anyhow::bail!("Remote cameras are disabled")
        };
        let (room, _) = self.camera_channel(&revision)?;
        Ok(credentials.camera_access(
            &room,
            name.as_str(),
            server_access::CameraLifetime::Publisher,
        )?)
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
            None | Some(CameraPublisher::Standalone) => true,
            Some(CameraPublisher::External { controller }) => self.provisioned(controller),
            Some(CameraPublisher::Usb { controller, .. }) => {
                self.groups().get(controller).is_some_and(|group| {
                    let media = &group.deployment.media;
                    media.cameras.contains_key(camera.name.as_str())
                        || media.usb_cameras.contains_key(camera.name.as_str())
                })
            }
        };
        ensure!(
            publishable && camera.robots.iter().all(|robot| self.provisioned(robot)),
            super::store::ConfigurationDenial::InvalidBinding
        );
        let _guard = self
            .publisher_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = (expected > 0)
            .then(|| self.store.read_camera(id))
            .transpose()?;
        let revoke = if let Some(previous) = previous
            && previous.camera.publisher == Some(CameraPublisher::Standalone)
            && (camera.publisher != previous.camera.publisher
                || camera.name != previous.camera.name)
            && let MediaCapabilities::LiveKit { credentials, .. } = &self.capabilities
        {
            let (room, _) = self.camera_channel(&previous)?;
            Some((room, previous.camera.name, credentials.clone()))
        } else {
            None
        };
        let saved = self
            .store
            .commit_camera(id, expected, camera, operator_proof)?;
        if let Some((room, name, credentials)) = revoke {
            let changed_at = std::time::SystemTime::now();
            tokio::spawn(async move {
                crate::web::revoke_publisher(&credentials, &room, &name, changed_at).await;
            });
        }
        Ok(saved)
    }

    fn record_robot(
        &self,
        group: &str,
        composition: &Composition,
        adopt: Option<&hebbian_contracts::RobotId>,
    ) -> Result<hebbian_contracts::RobotRecord> {
        ensure!(self.provisioned(group), "Unprovisioned controller");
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
