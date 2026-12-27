use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use hebbian_contracts::{
    CameraId, CameraRecord, CameraRevision, ConfigurationRevision, GroupConfiguration,
};
use sqlx_core::query_scalar::query_scalar;
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use tokio::runtime::Runtime;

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

fn database_error(error: sqlx_core::error::Error) -> anyhow::Error {
    let code = error
        .as_database_error()
        .and_then(sqlx_core::error::DatabaseError::code);
    let denial = match code.as_deref() {
        Some("42501") => ConfigurationDenial::Forbidden,
        Some("22023") => ConfigurationDenial::InvalidBinding,
        Some("23505") => ConfigurationDenial::Occupied,
        Some("40001") => ConfigurationDenial::Stale,
        _ => return error.into(),
    };
    anyhow::Error::new(error).context(denial)
}

pub(super) enum Store {
    Local(PathBuf),
    Postgres(PostgresStore),
}

impl Store {
    pub(super) fn open(directory: Option<&Path>) -> Result<Self> {
        match std::env::var("RUA_CONFIGURATION_DATABASE_URL") {
            Ok(url) => {
                ensure!(
                    directory.is_none(),
                    "Choose either local configuration storage or Postgres"
                );
                let namespace = std::env::var("RUA_CONFIGURATION_NAMESPACE")
                    .context("Postgres needs RUA_CONFIGURATION_NAMESPACE")?;
                ensure!(
                    !namespace.trim().is_empty(),
                    "Configuration namespace cannot be empty"
                );
                Ok(Self::Postgres(PostgresStore::open(&url, namespace)?))
            }
            Err(std::env::VarError::NotPresent) => {
                ensure!(
                    std::env::var_os("RUA_CONFIGURATION_NAMESPACE").is_none(),
                    "Configuration namespace requires a Postgres URL"
                );
                let directory = directory
                    .context("Set --configuration-directory for durable local configuration")?;
                std::fs::create_dir_all(directory)?;
                let directory = directory.canonicalize()?;
                drop_control_group_device_names(&directory)?;
                Ok(Self::Local(directory))
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn load_or_initialize(
        &self,
        group: &str,
        initial: &GroupConfiguration,
    ) -> Result<ConfigurationRevision> {
        let Self::Local(directory) = self else {
            return self.read(group);
        };
        let _lock = lock_group(directory, group)?;
        if file(directory, group).try_exists()? {
            let mut saved = self.read(group)?;
            let Some(previous) = read_baseline(directory, group)? else {
                // WHY: Without a baseline we cannot distinguish additions from exclusions.
                write_revision(directory, group, &saved, Some(initial))?;
                return Ok(saved);
            };
            if &previous == initial {
                return Ok(saved);
            }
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
            write_revision(directory, group, &saved, Some(initial))?;
            return Ok(saved);
        }
        {
            write_revision(
                directory,
                group,
                &ConfigurationRevision {
                    revision: 1,
                    configuration: initial.clone(),
                    verified_revision: None,
                    verified_configuration: None,
                },
                Some(initial),
            )?;
        }
        self.read(group)
    }

    pub(super) fn read(&self, group: &str) -> Result<ConfigurationRevision> {
        let stored = match self {
            Self::Local(directory) => crate::tools::read_json(&file(directory, group))?,
            Self::Postgres(database) => database.execute(group, Action::Read)?,
        };
        stored
            .configuration
            .validate()
            .map_err(anyhow::Error::msg)?;
        if let Some(verified) = &stored.verified_configuration {
            verified.validate().map_err(anyhow::Error::msg)?;
            ensure!(
                stored.verified_revision != Some(stored.revision)
                    || verified == &stored.configuration,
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

    pub(super) fn commit(
        &self,
        group: &str,
        expected: u64,
        target: &GroupConfiguration,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        target.validate().map_err(anyhow::Error::msg)?;
        match self {
            Self::Local(directory) => self.update_local(directory, group, expected, |stored| {
                if stored.configuration != *target {
                    stored.revision = stored
                        .revision
                        .checked_add(1)
                        .context("Revision overflow")?;
                    stored.configuration = target.clone();
                }
                Ok(())
            }),
            Self::Postgres(database) => database.execute(
                group,
                Action::Commit {
                    expected,
                    target,
                    operator_proof: operator_proof.ok_or(ConfigurationDenial::Forbidden)?,
                },
            ),
        }
    }

    pub(super) fn verify(
        &self,
        group: &str,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        match self {
            Self::Local(directory) => self.update_local(directory, group, expected, |stored| {
                stored.verified_revision = Some(stored.revision);
                stored.verified_configuration = Some(stored.configuration.clone());
                Ok(())
            }),
            Self::Postgres(database) => database.execute(
                group,
                Action::Verify {
                    expected,
                    operator_proof: operator_proof.ok_or(ConfigurationDenial::Forbidden)?,
                },
            ),
        }
    }

    fn update_local(
        &self,
        directory: &Path,
        group: &str,
        expected: u64,
        change: impl FnOnce(&mut ConfigurationRevision) -> Result<()>,
    ) -> Result<ConfigurationRevision> {
        let _lock = lock_group(directory, group)?;
        let mut current = self.read(group)?;
        ensure!(
            current.revision == expected,
            "Configuration changed. Refresh the plan."
        );
        let previous = current.clone();
        change(&mut current)?;
        if current != previous {
            write_revision(
                directory,
                group,
                &current,
                read_baseline(directory, group)?.as_ref(),
            )?;
        }
        Ok(current)
    }
}

impl Store {
    pub(super) fn list_cameras(&self) -> Result<Vec<CameraRevision>> {
        match self {
            Self::Local(directory) => {
                let root = directory.join(CAMERA_DIRECTORY);
                let mut cameras = Vec::new();
                match std::fs::read_dir(&root) {
                    Ok(entries) => {
                        for entry in entries {
                            let name = entry?.file_name();
                            let Ok(id) = CameraId::try_from(name.to_string_lossy().into_owned())
                            else {
                                continue;
                            };
                            cameras.push(self.read_camera(&id)?);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                // INVARIANT: Ordered by ID, as the hosted store lists them.
                cameras.sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));
                Ok(cameras)
            }
            Self::Postgres(database) => {
                database.camera_query("SELECT rua_configuration.list_cameras($1)", Vec::new())
            }
        }
    }

    pub(super) fn read_camera(&self, id: &CameraId) -> Result<CameraRevision> {
        match self {
            Self::Local(directory) => {
                let latest = latest_camera_revision(directory, id)?
                    .with_context(|| format!("No camera {id}"))?;
                self.read_camera_revision(id, latest)
            }
            Self::Postgres(database) => database.camera_query(
                "SELECT rua_configuration.read_camera($1, $2)",
                vec![CameraArgument::Text(id.to_string())],
            ),
        }
    }

    pub(super) fn read_camera_revision(
        &self,
        id: &CameraId,
        revision: u64,
    ) -> Result<CameraRevision> {
        let stored: CameraRevision = match self {
            Self::Local(directory) => {
                crate::tools::read_json(&camera_file(directory, id, revision))?
            }
            Self::Postgres(database) => {
                let revision = i64::try_from(revision)?;
                database.camera_query(
                    "SELECT rua_configuration.read_camera_revision($1, $2, $3)",
                    vec![
                        CameraArgument::Text(id.to_string()),
                        CameraArgument::Integer(revision),
                    ],
                )?
            }
        };
        ensure!(
            stored.id == *id && stored.revision > 0,
            "Inconsistent revision for camera {id}"
        );
        Ok(stored)
    }

    // INVARIANT: `expected` is the revision the change was planned against, or 0
    // to create the camera. A different current revision refuses the change.
    pub(super) fn commit_camera(
        &self,
        id: &CameraId,
        expected: u64,
        camera: &CameraRecord,
        operator_proof: Option<&str>,
    ) -> Result<CameraRevision> {
        match self {
            Self::Local(directory) => {
                // INVARIANT: One lock covers the whole registry, so the unique-name
                // check and the write cannot interleave with another camera's write.
                let _lock = lock_group(directory, CAMERA_DIRECTORY)?;
                let current = latest_camera_revision(directory, id)?.unwrap_or(0);
                if current != expected {
                    return Err(anyhow::Error::new(ConfigurationDenial::Stale));
                }
                if current > 0 {
                    let stored = self.read_camera_revision(id, current)?;
                    if stored.camera == *camera {
                        return Ok(stored);
                    }
                }
                if self
                    .list_cameras()?
                    .iter()
                    .any(|other| other.id != *id && other.camera.name == camera.name)
                {
                    return Err(anyhow::Error::new(ConfigurationDenial::Occupied));
                }
                let next = CameraRevision {
                    id: id.clone(),
                    revision: current.checked_add(1).context("Revision overflow")?,
                    camera: camera.clone(),
                };
                let folder = directory.join(CAMERA_DIRECTORY).join(id.as_str());
                std::fs::create_dir_all(&folder)?;
                let mut staged = tempfile::NamedTempFile::new_in(&folder)?;
                serde_json::to_writer_pretty(&mut staged, &next)?;
                staged.as_file().sync_all()?;
                // INVARIANT: A revision file is never replaced, so a run can always
                // resolve the revision it recorded.
                staged
                    .persist_noclobber(camera_file(directory, id, next.revision))
                    .map_err(|error| error.error)?;
                File::open(&folder)?.sync_all()?;
                Ok(next)
            }
            Self::Postgres(database) => {
                let expected = i64::try_from(expected)?;
                let camera = serde_json::to_value(camera)?;
                let proof = operator_proof.ok_or(ConfigurationDenial::Forbidden)?;
                database.camera_query(
                    "SELECT rua_configuration.commit_camera($1, $2, $3, $4, p_proof => $5)",
                    vec![
                        CameraArgument::Text(id.to_string()),
                        CameraArgument::Integer(expected),
                        CameraArgument::Json(camera),
                        CameraArgument::Text(proof.to_owned()),
                    ],
                )
            }
        }
    }
}

mod controllers;
mod robots;

const CAMERA_DIRECTORY: &str = "cameras";

enum CameraArgument {
    Text(String),
    Integer(i64),
    Json(serde_json::Value),
}

fn camera_file(directory: &Path, id: &CameraId, revision: u64) -> PathBuf {
    directory
        .join(CAMERA_DIRECTORY)
        .join(id.as_str())
        .join(format!("{revision}.json"))
}

fn latest_camera_revision(directory: &Path, id: &CameraId) -> Result<Option<u64>> {
    let folder = directory.join(CAMERA_DIRECTORY).join(id.as_str());
    let entries = match std::fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut latest = None;
    for entry in entries {
        let name = entry?.file_name();
        if let Some(revision) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|revision| revision.parse::<u64>().ok())
        {
            latest = latest.max(Some(revision));
        }
    }
    Ok(latest)
}

// WHY: Control groups were once named twice, by key and by `device`. Stored revisions
// are rewritten once so every reader sees only the current shape.
fn drop_control_group_device_names(directory: &Path) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") || !path.is_file() {
            continue;
        }
        let mut stored: serde_json::Value = crate::tools::read_json(&path)?;
        let mut changed = false;
        for key in ["configuration", "verified_configuration"] {
            let Some(control_groups) = stored
                .get_mut(key)
                .and_then(|configuration| configuration.get_mut("control_groups"))
                .and_then(serde_json::Value::as_object_mut)
            else {
                continue;
            };
            for control_group in control_groups
                .values_mut()
                .filter_map(serde_json::Value::as_object_mut)
            {
                changed |= control_group.remove("device").is_some();
            }
        }
        if changed {
            // INVARIANT: A reader sees the old file or the new one, never a
            // partial one, and the rewrite survives power loss like any revision.
            let mut staged = tempfile::NamedTempFile::new_in(directory)?;
            serde_json::to_writer_pretty(&mut staged, &stored)?;
            staged.as_file().sync_all()?;
            staged.persist(&path)?;
            File::open(directory)?.sync_all()?;
        }
    }
    Ok(())
}

fn file(directory: &Path, group: &str) -> PathBuf {
    directory.join(format!("{group}.json"))
}

struct GroupLock(File);

impl Drop for GroupLock {
    fn drop(&mut self) {
        // WHY: A concurrent fork can briefly inherit the descriptor before exec.
        // Release the lock when this writer exits even if that copy is still open.
        let _ = self.0.unlock();
    }
}

fn lock_group(directory: &Path, group: &str) -> Result<GroupLock> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .mode(0o600)
        .open(directory.join(format!(".{group}.lock")))?;
    lock.try_lock()
        .context("Another writer is updating this configuration")?;
    Ok(GroupLock(lock))
}

fn read_baseline(directory: &Path, group: &str) -> Result<Option<GroupConfiguration>> {
    #[derive(serde::Deserialize)]
    struct LocalBaseline {
        provisioning: Option<GroupConfiguration>,
    }
    let stored: LocalBaseline = crate::tools::read_json(&file(directory, group))?;
    Ok(stored.provisioning)
}

fn write_revision(
    directory: &Path,
    group: &str,
    revision: &ConfigurationRevision,
    provisioning: Option<&GroupConfiguration>,
) -> Result<()> {
    #[derive(serde::Serialize)]
    struct LocalRevision<'a> {
        #[serde(flatten)]
        revision: &'a ConfigurationRevision,
        provisioning: Option<&'a GroupConfiguration>,
    }
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(
        &mut staged,
        &LocalRevision {
            revision,
            provisioning,
        },
    )?;
    staged.as_file().sync_all()?;
    staged.persist(file(directory, group))?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Action<'a> {
    Read,
    Commit {
        expected: u64,
        target: &'a GroupConfiguration,
        operator_proof: &'a str,
    },
    Verify {
        expected: u64,
        operator_proof: &'a str,
    },
}

pub(super) struct PostgresStore {
    namespace: String,
    pool: PgPool,
    runtime: Runtime,
}

impl PostgresStore {
    fn open(url: &str, namespace: String) -> Result<Self> {
        let options = url
            .parse::<PgConnectOptions>()
            .map_err(|_| anyhow::anyhow!("Invalid Postgres configuration settings"))?;
        // CONSTRAINT: A local development database may explicitly disable TLS. Never downgrade a remote connection.
        let local = options
            .get_host()
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
        let options = if local && matches!(options.get_ssl_mode(), PgSslMode::Disable) {
            options
        } else {
            options.ssl_mode(PgSslMode::VerifyFull)
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("configuration-store")
            .enable_all()
            .build()?;
        let pool = {
            let _guard = runtime.enter();
            PgPoolOptions::new()
                .max_connections(2)
                .acquire_timeout(Duration::from_secs(3))
                .connect_lazy_with(options)
        };
        Ok(Self {
            namespace,
            pool,
            runtime,
        })
    }

    fn camera_query<Value: serde::de::DeserializeOwned>(
        &self,
        statement: &'static str,
        arguments: Vec<CameraArgument>,
    ) -> Result<Value> {
        self.optional_query(statement, arguments)?
            .context("No such record")
    }

    fn optional_query<Value: serde::de::DeserializeOwned>(
        &self,
        statement: &'static str,
        arguments: Vec<CameraArgument>,
    ) -> Result<Option<Value>> {
        let mut query =
            query_scalar::<_, Option<serde_json::Value>>(statement).bind(self.namespace.clone());
        for argument in arguments {
            query = match argument {
                CameraArgument::Text(value) => query.bind(value),
                CameraArgument::Integer(value) => query.bind(value),
                CameraArgument::Json(value) => query.bind(value),
            };
        }
        self.runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(10), query.fetch_one(&self.pool)).await
            })
            .context("Configuration store timed out. Read the record again before retrying.")?
            .map_err(database_error)?
            .map(serde_json::from_value)
            .transpose()
            .map_err(Into::into)
    }

    fn execute(&self, group: &str, action: Action<'_>) -> Result<ConfigurationRevision> {
        let statement = match action {
            Action::Read => "SELECT rua_configuration.read_group($1, $2)",
            // INVARIANT: Never pass a proof to a function expecting an operator name.
            Action::Commit { .. } => {
                "SELECT rua_configuration.commit_group($1, $2, $3, $4, p_proof => $5)"
            }
            Action::Verify { .. } => {
                "SELECT rua_configuration.verify_group($1, $2, $3, p_proof => $4)"
            }
        };
        let query = query_scalar::<_, Option<serde_json::Value>>(statement)
            .bind(&self.namespace)
            .bind(group);
        let query = match action {
            Action::Read => query,
            Action::Commit {
                expected,
                target,
                operator_proof,
            } => query
                .bind(i64::try_from(expected)?)
                .bind(serde_json::to_value(target)?)
                .bind(operator_proof),
            Action::Verify {
                expected,
                operator_proof,
            } => query.bind(i64::try_from(expected)?).bind(operator_proof),
        };
        let value = self
            .runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(10), query.fetch_one(&self.pool)).await
            })
            .context(
                "Configuration store timed out. Inspect the current revision before retrying.",
            )?
            .map_err(database_error)?
            .with_context(|| format!("No configuration has been provisioned for {group}"))?;
        Ok(serde_json::from_value(value)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_writer_can_lock_after_previous_writer_leaves_a_duplicate_descriptor() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let writer = lock_group(directory.path(), "pair")?;
        let inherited_descriptor = writer.0.try_clone()?;

        assert!(lock_group(directory.path(), "pair").is_err());
        drop(writer);
        let next_writer = lock_group(directory.path(), "pair")?;
        drop(inherited_descriptor);
        drop(next_writer);

        Ok(())
    }

    #[test]
    fn a_camera_name_belongs_to_one_camera() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::Local(directory.path().to_owned());
        let camera: CameraRecord = serde_json::from_value(serde_json::json!({"name": "overview"}))?;
        let first = CameraId::try_from("7f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        let second = CameraId::try_from("8f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        store.commit_camera(&first, 0, &camera, None)?;
        let refused = store.commit_camera(&second, 0, &camera, None);
        assert!(matches!(
            refused
                .as_ref()
                .map_err(|error| error.downcast_ref::<ConfigurationDenial>()),
            Err(Some(ConfigurationDenial::Occupied))
        ));
        Ok(())
    }

    #[test]
    fn camera_revisions_refuse_stale_writes_and_stay_readable_after_restart() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::Local(directory.path().to_owned());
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

        let restarted = Store::Local(directory.path().to_owned());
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
        let store = Store::Local(directory.path().to_owned());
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
        let store = Store::Local(directory.path().to_owned());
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
        let store = Store::Local(directory.path().to_owned());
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
        let restarted = Store::Local(directory.path().to_owned());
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
