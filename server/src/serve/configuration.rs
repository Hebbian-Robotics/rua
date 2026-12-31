mod control_groups;
mod management;
mod provisioner;
pub(crate) use provisioner::controller_credential;
mod store;

pub(crate) use store::{ConfigurationDenial, active_adapter, insert_controller, read_controller};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, ensure};
use hebbian_contracts::{
    CameraPublishIssuer, ControllerDeploymentMode, ControllerFleet, ControllerProvisioning,
    ControllerProvisioningRevision, Identifier,
};
use hebbian_rua_server::profile::{self, RobotProfile};
use hebbian_rua_server::web::{MediaCapabilities, WebSettings};
use serde::Deserialize;

use self::control_groups::SimulatorTimeouts;
use self::provisioner::{ControlGroupDefinitionSource, Provisioner};
use self::store::Store;
use super::{WorkDirectory, apply_camera_overrides, clear_simulator_control_groups};
use crate::commands::ServeArguments;
use crate::enrollment::{EnrollmentDatabase, EnrollmentPool, EnrollmentSlot};
use crate::run::{Admission, ControllerSource, run_supervised};

// INVARIANT: server.json holds only this server's own software settings.
// Controllers are records in the configuration store.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ServerConfiguration {
    #[serde(default)]
    robot_enrollment: Vec<EnrollmentSlot>,
    media_room_namespace: Option<uuid::Uuid>,
    // WHY: Controller records name TLS files, pairing codes and profile files
    // relative to this directory, so a record never holds a secret or an
    // absolute path. Relative to server.json; defaults to its directory.
    files_directory: Option<PathBuf>,
}

const DISCOVERED_CONTROLLER: &str = "main";

fn read_server_configuration(path: &Path) -> anyhow::Result<(ServerConfiguration, PathBuf)> {
    let path =
        std::fs::canonicalize(path).with_context(|| format!("Cannot open {}", path.display()))?;
    let document: serde_json::Value = crate::tools::read_json(&path)?;
    reject_superseded_layout(&document)
        .with_context(|| format!("Update {} for this server version", path.display()))?;
    let configuration: ServerConfiguration = serde_json::from_value(document)
        .with_context(|| format!("Cannot parse {}", path.display()))?;
    let directory = path
        .parent()
        .context("Server config has no parent directory")?;
    let files_directory = configuration
        .files_directory
        .as_ref()
        .map_or_else(|| directory.to_owned(), |files| directory.join(files));
    Ok((configuration, files_directory))
}

// WHY: Name the change for configuration keys this version no longer reads, rather
// than reporting a generic unknown field.
fn reject_superseded_layout(document: &serde_json::Value) -> anyhow::Result<()> {
    for key in [
        "controllers",
        "arms",
        "control_groups",
        "shared_cameras",
        "api_groups",
        "cameras",
        "usb_cameras",
    ] {
        if document.get(key).is_some() {
            anyhow::bail!(
                "server.json no longer describes controllers, control groups or cameras; remove {key}. \
                 Provision each controller using `rua operator controllers apply` against a managed server. \
                 See docs/controller-configuration.md"
            );
        }
    }
    Ok(())
}

// WHY: An unmanaged server runs the records in its database, or
// the local device it discovers when it has none. Nobody edits them over HTTP.
struct LocalControllers {
    provisioner: Provisioner,
    records: LocalRecords,
}

enum LocalRecords {
    Store(Store),
    Discovered {
        profile: Box<RobotProfile>,
        provisioning: Box<ControllerProvisioning>,
    },
}

impl ControllerSource for LocalControllers {
    fn fleet(&self) -> anyhow::Result<ControllerFleet> {
        match &self.records {
            LocalRecords::Store(store) => store.list_controllers(),
            LocalRecords::Discovered { provisioning, .. } => Ok(ControllerFleet {
                generation: 1,
                controllers: vec![ControllerProvisioningRevision {
                    controller: Identifier::try_from(DISCOVERED_CONTROLLER.to_owned())
                        .map_err(anyhow::Error::msg)?,
                    revision: 1,
                    provisioning: provisioning.as_ref().clone(),
                    retired_unix_millis: None,
                }],
            }),
        }
    }

    fn admit(
        &self,
        controller: &str,
        provisioning: &ControllerProvisioning,
    ) -> anyhow::Result<Admission> {
        let control_groups = match &self.records {
            LocalRecords::Store(_) => ControlGroupDefinitionSource::Provisioned,
            LocalRecords::Discovered { profile, .. } => {
                ControlGroupDefinitionSource::Discovered(profile)
            }
        };
        let template = self
            .provisioner
            .template(controller, provisioning, &control_groups)?;
        Ok(Admission {
            deployment: template.deployment,
            revision: None,
        })
    }

    fn release(&self, controller: &str) {
        self.provisioner.release(controller);
    }
}

fn discovered_provisioning(
    profile: &RobotProfile,
    arguments: &mut ServeArguments,
) -> ControllerProvisioning {
    let mut cameras = profile.cameras.clone();
    let mut usb_cameras = profile.usb_cameras.clone();
    apply_camera_overrides(
        &mut cameras,
        &mut usb_cameras,
        std::mem::take(&mut arguments.cameras),
    );
    ControllerProvisioning {
        deployment: ControllerDeploymentMode::Hardware,
        control_groups: BTreeMap::new(),
        storage_id: None,
        media_address: None,
        camera_publish_issuer: CameraPublishIssuer::default(),
        cameras,
        usb_cameras,
    }
}

fn provisioner(
    arguments: &ServeArguments,
    web: &WebSettings,
    settings: &ServerConfiguration,
    files_directory: PathBuf,
    work_directory: &Path,
) -> anyhow::Result<Provisioner> {
    let profile_directory = arguments
        .profile_directory
        .clone()
        .map_or_else(profile::default_profile_directory, Ok)?;
    let trace_root = arguments.trace_directory.clone().unwrap_or_else(|| {
        provisioner::RobotStorageRoots::new(&web.recordings_directory).default_traces
    });
    Ok(Provisioner::new(
        provisioner::Directories {
            files: files_directory,
            profiles: profile_directory,
            traces: trace_root,
            work: work_directory.to_owned(),
        },
        web.clone(),
        arguments.media_address,
        settings.media_room_namespace,
        SimulatorTimeouts {
            connect_seconds: arguments.simulator_connect_seconds,
            reply_seconds: arguments.simulator_reply_seconds,
        },
    ))
}

fn read_settings(arguments: &ServeArguments) -> anyhow::Result<(ServerConfiguration, PathBuf)> {
    match &arguments.config {
        Some(path) => read_server_configuration(path),
        None => Ok((ServerConfiguration::default(), std::env::current_dir()?)),
    }
}

// WHY: Previews each record's default configuration without touching the live
// work directory, reading credentials or acquiring a device.
pub(crate) fn check_setup(
    mut arguments: ServeArguments,
    mut web: WebSettings,
) -> anyhow::Result<()> {
    let (settings, files_directory) = read_settings(&arguments)?;
    ensure!(
        !arguments.selection.is_explicit(),
        "A setup check uses controller records and cannot select a device"
    );
    let store = Store::open()?;
    let scratch = tempfile::tempdir()?;
    web.recordings_directory = scratch.path().join("recordings");
    arguments.trace_directory = Some(scratch.path().join("traces"));
    let provisioner = provisioner(&arguments, &web, &settings, files_directory, scratch.path())?;
    let mut configurations = BTreeMap::new();
    for record in store.list_controllers()?.controllers {
        if record.retired_unix_millis.is_some() {
            continue;
        }
        let name = record.controller.as_str();
        let provisioning = &record.provisioning;
        let control_groups =
            provisioner.preview_control_groups_without_claiming_resources(name, provisioning)?;
        let target = management::defaults(
            &control_groups,
            provisioning
                .cameras
                .keys()
                .chain(provisioning.usb_cameras.keys()),
        )?;
        configurations.insert(name.to_owned(), target);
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

// INVARIANT: Allocate the controller and its membership in one database.
fn enrollment_store(
    store: Option<&Store>,
    extensions: &crate::ServerExtensions,
    slots: &mut [EnrollmentSlot],
    default_media_address: std::net::SocketAddr,
) -> anyhow::Result<EnrollmentDatabase> {
    let inventory = store.context("Robot enrollment requires a controller inventory")?;
    let managed = inventory.database.namespace().is_some();
    ensure!(
        managed == extensions.workspace_catalog.is_some(),
        "Robot enrollment requires matching inventory and workspace catalog"
    );
    if managed {
        // WHY: The authority checks effective media ports across all
        // controllers. Built-in records retain their optional override.
        for slot in slots {
            slot.media_address.get_or_insert(default_media_address);
        }
    }
    Ok(inventory.database.clone().into())
}

pub(crate) fn serve(
    mut arguments: ServeArguments,
    web: &WebSettings,
    extensions: crate::ServerExtensions,
) -> anyhow::Result<()> {
    let (settings, files_directory) = read_settings(&arguments)?;
    let token = std::env::var_os("RUA_MANAGEMENT_TOKEN");
    let source = Store::open()?;
    if token.is_none() {
        source.require_unmanaged()?;
    }
    let database = source.workspace_database();
    // WHY: A fresh default instance still supports device discovery. Selecting a database
    // explicitly starts an empty fleet until the operator provisions the first controller.
    let explicit_device = arguments.selection.is_explicit();
    let has_records = token.is_some() || !source.list_controllers()?.controllers.is_empty();
    ensure!(
        !explicit_device || !has_records,
        "Device selection cannot be combined with controller records"
    );
    let store = (has_records
        || (!explicit_device && std::env::var_os("RUA_DATABASE_URL").is_some()))
    .then_some(source);
    ensure!(
        store.is_none() || arguments.cameras.is_empty(),
        "--camera applies only to a discovered robot. Add cameras to the controller's record"
    );
    let capabilities = MediaCapabilities::resolve(web)?;
    let work_directory = WorkDirectory::open(arguments.work_directory.take())?;
    let directory = work_directory.path();
    clear_simulator_control_groups(directory)?;
    let mut provisioner = provisioner(
        &arguments,
        web,
        &settings,
        files_directory.clone(),
        directory,
    )?;
    let mut slots = settings.robot_enrollment;
    if !slots.is_empty() {
        ensure!(
            token.is_some(),
            "Robot enrollment requires RUA_MANAGEMENT_TOKEN"
        );
        controller_credential("enrollment")?;
        let inventory = enrollment_store(
            store.as_ref(),
            &extensions,
            &mut slots,
            arguments.media_address,
        )?;
        provisioner.enrollment = Some(Arc::new(EnrollmentPool::new(
            inventory,
            slots,
            &files_directory,
            provisioner.profile_directory(),
            arguments.media_address,
        )?));
    }
    match (store, token) {
        (Some(store), Some(token)) => management::start(
            store,
            provisioner,
            &token,
            &arguments,
            &capabilities,
            directory,
            settings.media_room_namespace,
            extensions,
        ),
        (store, _) => {
            let records = if let Some(store) = store {
                LocalRecords::Store(store)
            } else {
                // WHY: Automatic discovery can install calibrations, so it
                // runs only once the media prerequisites are known good.
                let profile = arguments
                    .selection
                    .select(provisioner.profile_directory())?;
                let provisioning = discovered_provisioning(&profile, &mut arguments);
                LocalRecords::Discovered {
                    profile: Box::new(profile),
                    provisioning: Box::new(provisioning),
                }
            };
            run_supervised(
                Arc::new(LocalControllers {
                    provisioner,
                    records,
                }),
                &arguments.http,
                &capabilities,
                None,
                database,
                extensions,
            )
        }
    }
}
