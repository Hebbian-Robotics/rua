use anyhow::{Context, Result, ensure};
use hebbian_contracts::{
    CameraId, CameraRecord, CameraRevision, ConfigurationRevision, GroupConfiguration,
};

use crate::database::{Connection, Database, InventoryAuthority, PostgresDatabase, params};
use crate::inventory::GroupChange;

mod approvals;
mod controllers;
mod robots;

pub(crate) use controllers::{active_adapter, insert_controller, read_controller};

#[derive(Debug, Clone, Copy)]
pub(crate) enum ConfigurationDenial {
    Forbidden,
    InvalidBinding,
    Occupied,
    Stale,
}

impl std::error::Error for ConfigurationDenial {}

impl std::fmt::Display for ConfigurationDenial {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Forbidden => "The operator cannot modify this configuration",
            Self::InvalidBinding => "The binding is outside the provisioned inventory",
            Self::Occupied => "Another assignment already owns this binding",
            Self::Stale => "The configuration has changed. Refresh the plan.",
        })
    }
}

pub(super) struct Store {
    pub(super) database: Database,
}

impl From<Database> for Store {
    fn from(database: Database) -> Self {
        Self { database }
    }
}

impl Store {
    pub(super) fn open(extensions: &crate::ServerExtensions) -> Result<Self> {
        // INVARIANT: An unsupported storage selection must never open a different fleet.
        for setting in ["RUA_CONFIGURATION_DIRECTORY", "RUA_WORKSPACE_DATABASE"] {
            ensure!(
                std::env::var_os(setting).is_none(),
                "Unsupported storage setting {setting}"
            );
        }
        if let Some(storage) = extensions.workspace_storage
            && let Some(inventory) = (storage.inventory)()?
        {
            ensure!(
                std::env::var_os("RUA_DATABASE_URL").is_none(),
                "Unset RUA_DATABASE_URL when supplying your own inventory"
            );
            return Ok(
                Database::Postgres(std::sync::Arc::new(PostgresDatabase::Inventory(inventory)))
                    .into(),
            );
        }
        ensure!(
            std::env::var_os("RUA_CONFIGURATION_DATABASE_URL").is_none()
                && std::env::var_os("RUA_CONFIGURATION_NAMESPACE").is_none(),
            "RUA_CONFIGURATION_DATABASE_URL and RUA_CONFIGURATION_NAMESPACE require an inventory extension"
        );
        Ok(Database::configured()?.into())
    }

    // INVARIANT: The inventory login has no general workspace privileges.
    pub(super) fn workspace_database(&self) -> Result<Option<Database>> {
        Ok(match self.database.inventory_authority()? {
            InventoryAuthority::Server => Some(self.database.clone()),
            InventoryAuthority::Provisioned(_) => None,
        })
    }

    pub(super) fn require_unmanaged(&self) -> Result<()> {
        let database = self
            .workspace_database()?
            .context("Set RUA_MANAGEMENT_TOKEN to serve managed inventory")?;
        let managed = database.read(|connection| {
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM rua_group_configurations)",
                &[],
                |row| row.get::<bool>(0),
            )
        })?;
        ensure!(
            !managed,
            "Set RUA_MANAGEMENT_TOKEN to run saved controller configurations"
        );
        Ok(())
    }

    pub(super) fn load_or_initialize(
        &self,
        group: &str,
        initial: &GroupConfiguration,
    ) -> Result<ConfigurationRevision> {
        // WHY: Only a provisioning authority may create its initial group revision.
        if let InventoryAuthority::Provisioned(_) = self.database.inventory_authority()? {
            return self.read(group);
        }
        self.database.write(|connection| {
            let saved = match read_group(connection, group)? {
                Some((saved, previous)) if &previous == initial => return Ok(saved),
                Some((mut saved, previous)) => {
                    reconcile_provisioning(&mut saved, &previous, initial)?;
                    saved
                }
                None => {
                    initial.validate().map_err(anyhow::Error::msg)?;
                    ConfigurationRevision {
                        revision: 1,
                        configuration: initial.clone(),
                        verified_revision: None,
                        verified_configuration: None,
                    }
                }
            };
            connection.execute(
                "INSERT INTO rua_group_configurations (controller_id, revision_record, baseline)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (controller_id) DO UPDATE SET
                     revision_record = excluded.revision_record, baseline = excluded.baseline",
                params![
                    group,
                    serde_json::to_string(&saved)?,
                    serde_json::to_string(initial)?
                ],
            )?;
            Ok(saved)
        })
    }

    pub(super) fn read(&self, group: &str) -> Result<ConfigurationRevision> {
        self.database
            .read(|connection| current_revision(connection, group))
    }

    pub(super) fn commit(
        &self,
        group: &str,
        expected: u64,
        target: &GroupConfiguration,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        target.validate().map_err(anyhow::Error::msg)?;
        self.update_revision(group, expected, operator_proof, Some(target))
    }

    pub(super) fn verify(
        &self,
        group: &str,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        self.update_revision(group, expected, operator_proof, None)
    }

    fn update_revision(
        &self,
        group: &str,
        expected: u64,
        operator_proof: Option<&str>,
        target: Option<&GroupConfiguration>,
    ) -> Result<ConfigurationRevision> {
        self.edit(operator_proof, |connection, approval| {
            let mut current = current_revision(connection, group)?;
            ensure!(current.revision == expected, ConfigurationDenial::Stale);
            if let Some(approval) = approval {
                let change = target.map_or(GroupChange::Verify, GroupChange::Commit);
                let approved = connection.with_postgres(async |transaction| {
                    approval
                        .policy
                        .approve_group(transaction, group, expected, approval.proof, change)
                        .await
                })?;
                return validate_revision(group, approved);
            }
            if let Some(configuration) = target {
                if current.configuration == *configuration {
                    return Ok(current);
                }
                current.revision = current
                    .revision
                    .checked_add(1)
                    .context("Revision overflow")?;
                current.configuration = configuration.clone();
            } else {
                if current.verified_revision == Some(current.revision) {
                    return Ok(current);
                }
                current.verified_revision = Some(current.revision);
                current.verified_configuration = Some(current.configuration.clone());
            }
            connection.execute(
                "UPDATE rua_group_configurations SET revision_record = $1 WHERE controller_id = $2",
                params![serde_json::to_string(&current)?, group],
            )?;
            Ok(current)
        })
    }

    pub(super) fn list_cameras(&self) -> Result<Vec<CameraRevision>> {
        self.database.read(|connection| {
            let mut cameras = connection.query_all(
                "SELECT camera_id, revision, record FROM rua_cameras
                 JOIN rua_camera_revisions USING (camera_id, revision)",
                params![],
                |row| camera_record(&row.get::<String>(0)?, row.get(1)?, &row.get::<String>(2)?),
            )?;
            // INVARIANT: Sort identically under any database collation.
            cameras.sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));
            Ok(cameras)
        })
    }

    pub(super) fn read_camera(&self, id: &CameraId) -> Result<CameraRevision> {
        self.database.read(|connection| {
            current_camera(connection, id)?.with_context(|| format!("No camera {id}"))
        })
    }

    pub(super) fn read_camera_revision(
        &self,
        id: &CameraId,
        revision: u64,
    ) -> Result<CameraRevision> {
        self.database.read(|connection| {
            let revision = i64::try_from(revision)?;
            connection.query_row(
                "SELECT record FROM rua_camera_revisions WHERE camera_id = $1 AND revision = $2",
                params![id.as_str(), revision],
                |row| camera_record(id.as_str(), revision, &row.get::<String>(0)?),
            )
        })
    }

    // INVARIANT: The registry holds the current names. Changing a name frees it
    // immediately, while a run may still read any previous revision by ID.
    pub(super) fn commit_camera(
        &self,
        id: &CameraId,
        expected: u64,
        camera: &CameraRecord,
        operator_proof: Option<&str>,
    ) -> Result<CameraRevision> {
        self.edit(operator_proof, |connection, approval| {
            let current = current_camera(connection, id)?;
            ensure!(
                current.as_ref().map_or(0, |stored| stored.revision) == expected,
                ConfigurationDenial::Stale
            );
            if let Some(approval) = approval {
                let approved = connection.with_postgres(async |transaction| {
                    approval.policy.approve_camera(transaction, id, expected, approval.proof, camera).await
                })?;
                ensure!(approved.id == *id && approved.revision > 0, "Invalid camera approval for {id}");
                return Ok(approved);
            }
            if let Some(stored) = current && stored.camera == *camera {
                return Ok(stored);
            }
            let occupied = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM rua_cameras WHERE name = $1 AND camera_id <> $2)",
                params![camera.name.as_str(), id.as_str()],
                |row| row.get::<bool>(0),
            )?;
            ensure!(!occupied, ConfigurationDenial::Occupied);
            let next = CameraRevision {
                id: id.clone(),
                revision: expected.checked_add(1).context("Revision overflow")?,
                camera: camera.clone(),
            };
            let revision = i64::try_from(next.revision)?;
            connection.execute(
                "INSERT INTO rua_camera_revisions (camera_id, revision, record) VALUES ($1, $2, $3)",
                params![id.as_str(), revision, serde_json::to_string(&next)?],
            )?;
            connection.execute(
                "INSERT INTO rua_cameras (camera_id, revision, name) VALUES ($1, $2, $3)
                 ON CONFLICT (camera_id) DO UPDATE SET revision = excluded.revision, name = excluded.name",
                params![id.as_str(), revision, camera.name.as_str()],
            )?;
            Ok(next)
        })
    }
}

fn camera_record(id: &str, revision: i64, serialized: &str) -> Result<CameraRevision> {
    let stored: CameraRevision = serde_json::from_str(serialized)?;
    ensure!(
        stored.id.as_str() == id && revision > 0 && stored.revision == u64::try_from(revision)?,
        "Inconsistent revision for camera {id}"
    );
    Ok(stored)
}

fn current_camera(connection: &Connection, id: &CameraId) -> Result<Option<CameraRevision>> {
    connection.query_optional(
        "SELECT revision, record FROM rua_cameras
         JOIN rua_camera_revisions USING (camera_id, revision)
         WHERE camera_id = $1",
        params![id.as_str()],
        |row| camera_record(id.as_str(), row.get(0)?, &row.get::<String>(1)?),
    )
}

fn read_group(
    connection: &Connection,
    group: &str,
) -> Result<Option<(ConfigurationRevision, GroupConfiguration)>> {
    connection.query_optional(
        "SELECT revision_record, baseline FROM rua_group_configurations WHERE controller_id = $1",
        params![group],
        |row| {
            let saved = serde_json::from_str(&row.get::<String>(0)?)?;
            let baseline = serde_json::from_str(&row.get::<String>(1)?)?;
            Ok((validate_revision(group, saved)?, baseline))
        },
    )
}

fn current_revision(connection: &Connection, group: &str) -> Result<ConfigurationRevision> {
    let saved = connection
        .query_optional(
            "SELECT revision_record FROM rua_group_configurations WHERE controller_id = $1",
            params![group],
            |row| Ok(serde_json::from_str(&row.get::<String>(0)?)?),
        )?
        .with_context(|| format!("No configuration has been provisioned for {group}"))?;
    validate_revision(group, saved)
}

fn validate_revision(group: &str, stored: ConfigurationRevision) -> Result<ConfigurationRevision> {
    stored
        .configuration
        .validate()
        .map_err(anyhow::Error::msg)?;
    if let Some(verified) = &stored.verified_configuration {
        verified.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            stored.verified_revision != Some(stored.revision) || verified == &stored.configuration,
            "Verified settings differ from the current revision for group {group}"
        );
    }
    ensure!(
        stored.revision > 0
            && stored.verified_revision.is_some() == stored.verified_configuration.is_some()
            && stored
                .verified_revision
                .is_none_or(|value| value > 0 && value <= stored.revision),
        "Inconsistent configuration revision for group {group}"
    );
    Ok(stored)
}

fn reconcile_provisioning(
    saved: &mut ConfigurationRevision,
    previous: &GroupConfiguration,
    initial: &GroupConfiguration,
) -> Result<()> {
    let configuration = &mut saved.configuration;
    let before = configuration.clone();
    // WHY: Preserve operator exclusions on restart. Only a newly provisioned
    // device should enter the selection automatically.
    configuration.control_groups.retain(|name, binding| {
        match initial.control_groups.get(name) {
            Some(control_group) => {
                // WHY: Fixed mounts omit absolute poses. Drop a copied default
                // so the mount can move, but keep a distinct operator override.
                if control_group.base_pose.is_none()
                    && previous
                        .control_groups
                        .get(name)
                        .is_some_and(|old| old.base_pose == binding.base_pose)
                {
                    binding.base_pose = None;
                }
                binding.serial.is_none() || binding.serial == control_group.serial
            }
            None => {
                binding.serial.is_some()
                    && !initial
                        .control_groups
                        .values()
                        .any(|control_group| control_group.serial == binding.serial)
                    && !previous.control_groups.contains_key(name)
            }
        }
    });
    for (name, binding) in &initial.control_groups {
        if previous
            .control_groups
            .get(name)
            .is_none_or(|old| old.serial != binding.serial)
        {
            configuration
                .control_groups
                .entry(name.clone())
                .or_insert_with(|| binding.clone());
        }
    }
    configuration.cameras.retain(|name, _| {
        initial.cameras.contains_key(name) || !previous.cameras.contains_key(name)
    });
    for (name, camera) in &initial.cameras {
        if !previous.cameras.contains_key(name) {
            configuration
                .cameras
                .entry(name.clone())
                .or_insert_with(|| camera.clone());
        }
    }
    for camera in configuration.cameras.values_mut() {
        if let Some(hebbian_contracts::CameraPlacement::Wrist { arm: control_group }) =
            &camera.placement
            && !configuration.control_groups.contains_key(control_group)
        {
            camera.placement = None;
        }
    }
    configuration.validate().map_err(anyhow::Error::msg)?;
    if *configuration != before {
        saved.revision = saved.revision.checked_add(1).context("Revision overflow")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn local_store(directory: &Path) -> Result<Store> {
        Ok(Store::from(Database::sqlite(
            &directory.join("rua.sqlite3"),
        )?))
    }

    #[test]
    fn renaming_a_camera_releases_its_name_and_keeps_its_recorded_revision() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = local_store(directory.path())?;
        let camera: CameraRecord = serde_json::from_value(serde_json::json!({"name": "overview"}))?;
        let first = CameraId::try_from("7f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        let second = CameraId::try_from("8f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        let original = store.commit_camera(&first, 0, &camera, None)?;
        let refused = store.commit_camera(&second, 0, &camera, None);
        assert!(matches!(
            refused
                .as_ref()
                .map_err(|error| error.downcast_ref::<ConfigurationDenial>()),
            Err(Some(ConfigurationDenial::Occupied))
        ));
        let renamed: CameraRecord = serde_json::from_value(serde_json::json!({"name":"side"}))?;
        let updated = store.commit_camera(&first, original.revision, &renamed, None)?;
        let replacement = store.commit_camera(&second, 0, &camera, None)?;
        assert_eq!(store.list_cameras()?, vec![updated, replacement]);
        assert_eq!(store.read_camera_revision(&first, 1)?, original);
        Ok(())
    }

    #[test]
    fn camera_revisions_refuse_stale_writes_and_stay_readable_after_restart() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = local_store(directory.path())?;
        let id = CameraId::try_from("7f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        let mut camera: CameraRecord = serde_json::from_value(serde_json::json!({
            "name": "overview",
            "publisher": {"kind": "usb", "controller": "left", "port": "usb-1"},
            "robots": ["left"]
        }))?;
        let created = store.commit_camera(&id, 0, &camera, None)?;
        assert!(store.commit_camera(&id, 0, &camera, None).is_err());

        camera.publisher = Some(serde_json::from_value(
            serde_json::json!({"kind": "usb", "controller": "right", "port": "usb-2"}),
        )?);
        let moved = store.commit_camera(&id, created.revision, &camera, None)?;
        assert!(
            store
                .commit_camera(&id, created.revision, &camera, None)
                .is_err()
        );

        let restarted = local_store(directory.path())?;
        assert_eq!(restarted.read_camera(&id)?, moved);
        assert_eq!(
            restarted.read_camera_revision(&id, created.revision)?,
            created
        );
        assert_eq!(restarted.list_cameras()?, vec![moved]);
        Ok(())
    }

    #[test]
    fn provisioning_additions_preserve_operator_exclusions_across_restarts() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = local_store(directory.path())?;
        let original = serde_json::from_value(serde_json::json!({
            "control_groups":{"left":{}, "right":{}}, "cameras":{"old":{}}
        }))?;
        let first = store.load_or_initialize("pair", &original)?;
        let selected = serde_json::from_value(serde_json::json!({"control_groups":{"left":{}}}))?;
        store.commit("pair", first.revision, &selected, None)?;
        let expanded: GroupConfiguration = serde_json::from_value(serde_json::json!({
            "control_groups":{"left":{}, "right":{}, "extra":{}}, "cameras":{"old":{}, "new":{}}
        }))?;
        let next = store.load_or_initialize("pair", &expanded)?;
        assert_eq!(
            next.configuration,
            serde_json::from_value(serde_json::json!({
                "control_groups":{"left":{}, "extra":{}}, "cameras":{"new":{}}
            }))?
        );
        assert_eq!(store.load_or_initialize("pair", &expanded)?, next);
        Ok(())
    }

    #[test]
    fn adopting_fixed_mounts_releases_inherited_poses_but_preserves_operator_edits() -> Result<()> {
        use hebbian_contracts::{BasePose, ControllerProvisioning};
        use serde_json::json;

        let directory = tempfile::tempdir()?;
        let store = local_store(directory.path())?;
        let pose = |x| BasePose {
            position_meters: [x, 0.0, 0.0],
            yaw_radians: 0.0,
        };
        let original: GroupConfiguration = serde_json::from_value(json!({"control_groups":{
            "root":{"base_pose":pose(1.0)},
            "arm":{"base_pose":pose(2.0)}
        }}))?;
        let mounted: GroupConfiguration =
            serde_json::from_value(json!({"control_groups":{"root":{}, "arm":{}}}))?;
        let record: ControllerProvisioning = serde_json::from_value(json!({
            "deployment":{"mode":"stand_in"},
            "control_groups":{
                "root":{"source":"profile", "profile":"robot", "profile_control_group":"root",
                        "base_pose":pose(1.0)},
                "arm":{"source":"profile", "profile":"robot", "profile_control_group":"arm",
                       "relative_to":"root", "base_pose":pose(1.0)}
            }
        }))?;

        let first = store.load_or_initialize("pair", &original)?;
        store.verify("pair", first.revision, None)?;
        let adopted = store.load_or_initialize("pair", &mounted)?;
        assert_eq!(adopted.configuration, mounted);
        assert_eq!(adopted.revision, first.revision + 1);
        assert_eq!(adopted.verified_configuration.as_ref(), Some(&original));

        let mut moved = adopted.configuration;
        moved
            .control_groups
            .get_mut("root")
            .context("root")?
            .base_pose = Some(pose(3.0));
        store.commit("pair", adopted.revision, &moved, None)?;
        let restarted = store.load_or_initialize("pair", &mounted)?;
        let poses = record
            .resolved_base_poses(Some(&restarted.configuration))
            .map_err(anyhow::Error::msg)?;
        assert_eq!(poses["arm"], pose(4.0));

        let first = store.load_or_initialize("custom", &original)?;
        let edited = serde_json::from_value(json!({"control_groups":{
            "root":{}, "arm":{"base_pose":pose(4.0)}
        }}))?;
        store.commit("custom", first.revision, &edited, None)?;
        let saved = store.load_or_initialize("custom", &mounted)?;
        assert_eq!(saved.configuration, edited);
        assert!(
            record
                .resolved_base_poses(Some(&saved.configuration))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn stale_write_does_not_undo_a_commit_after_restart() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = local_store(directory.path())?;
        let original: GroupConfiguration =
            serde_json::from_value(serde_json::json!({"control_groups":{"left":{}}}))?;
        let first = store.load_or_initialize("pair", &original)?;
        store.verify("pair", first.revision, None)?;
        let mut changed = original.clone();
        changed.host = Some("new-host".into());
        let second = store.commit("pair", first.revision, &changed, None)?;
        assert!(
            store
                .commit("pair", first.revision, &original, None)
                .is_err()
        );
        assert!(store.verify("pair", first.revision, None).is_err());
        let restarted = local_store(directory.path())?;
        let restored = restarted.load_or_initialize("pair", &original)?;
        assert_eq!(restored.verified_configuration, Some(original));
        assert_eq!(restored.configuration, changed);
        assert_eq!(restored.revision, second.revision);
        assert_eq!(
            restarted.commit("pair", second.revision, &changed, None)?,
            restored
        );
        Ok(())
    }
}
