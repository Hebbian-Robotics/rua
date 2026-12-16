use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hebbian_contracts::{Composition, RobotId, RobotRecord};
use sha2::{Digest, Sha256};

use super::{CameraArgument, Store, lock_group};

const ROBOT_DIRECTORY: &str = "robots";
const CURRENT_DIRECTORY: &str = "current";

// INVARIANT: The hash covers the composition's canonical JSON: maps are sorted,
// so equal compositions always hash equally.
fn composition_sha256(composition: &Composition) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(
        composition,
    )?)))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

fn record_file(directory: &Path, id: &RobotId) -> PathBuf {
    directory.join(ROBOT_DIRECTORY).join(format!("{id}.json"))
}

fn retired_file(directory: &Path, id: &RobotId) -> PathBuf {
    directory
        .join(ROBOT_DIRECTORY)
        .join(format!("{id}.retired"))
}

fn current_file(directory: &Path, controller: &str) -> PathBuf {
    directory
        .join(ROBOT_DIRECTORY)
        .join(CURRENT_DIRECTORY)
        .join(controller)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let folder = path.parent().context("Robot path has no folder")?;
    std::fs::create_dir_all(folder)?;
    let mut staged = tempfile::NamedTempFile::new_in(folder)?;
    std::io::Write::write_all(&mut staged, bytes)?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    File::open(folder)?.sync_all()?;
    Ok(())
}

fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let folder = path.parent().context("Robot path has no folder")?;
    std::fs::create_dir_all(folder)?;
    let mut staged = tempfile::NamedTempFile::new_in(folder)?;
    std::io::Write::write_all(&mut staged, bytes)?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|error| error.error)?;
    File::open(folder)?.sync_all()?;
    Ok(())
}

fn read_local(directory: &Path, id: &RobotId) -> Result<Option<RobotRecord>> {
    let bytes = match std::fs::read(record_file(directory, id)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut record: RobotRecord = serde_json::from_slice(&bytes)?;
    record.retired_unix_millis = match std::fs::read_to_string(retired_file(directory, id)) {
        Ok(millis) => Some(millis.trim().parse()?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    Ok(Some(record))
}

fn current_local(directory: &Path, controller: &str) -> Result<Option<RobotRecord>> {
    let id = match std::fs::read_to_string(current_file(directory, controller)) {
        Ok(id) => RobotId::try_from(id.trim().to_owned()).map_err(anyhow::Error::msg)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    read_local(directory, &id)
}

impl Store {
    // INVARIANT: Recording the same composition again keeps the robot. Any other
    // composition mints a new robot and retires the previous one.
    pub(in crate::serve) fn record_robot(
        &self,
        controller: &str,
        composition: &Composition,
    ) -> Result<RobotRecord> {
        let sha256 = composition_sha256(composition)?;
        match self {
            Self::Local(directory) => {
                let _lock = lock_group(directory, ROBOT_DIRECTORY)?;
                let previous = current_local(directory, controller)?;
                // WHY: Before compositions were recorded, the robot already had the
                // ID people use. The hosted store adopts it; a local store mints.
                if let Some(current) = &previous
                    && current.composition_sha256.as_deref() == Some(sha256.as_str())
                {
                    return Ok(current.clone());
                }
                let id = RobotId::try_from(uuid::Uuid::new_v4().to_string())
                    .map_err(anyhow::Error::msg)?;
                let minted = now_millis();
                let record = RobotRecord {
                    id: id.clone(),
                    controller: controller.to_owned(),
                    composition: Some(composition.clone()),
                    composition_sha256: Some(sha256),
                    minted_unix_millis: minted,
                    retired_unix_millis: None,
                };
                write_new(
                    &record_file(directory, &id),
                    &serde_json::to_vec_pretty(&record)?,
                )?;
                if let Some(previous) = previous {
                    write_new(
                        &retired_file(directory, &previous.id),
                        minted.to_string().as_bytes(),
                    )?;
                }
                replace(&current_file(directory, controller), id.as_str().as_bytes())?;
                Ok(record)
            }
            Self::Postgres(database) => database.camera_query(
                "SELECT rua_configuration.record_robot($1, $2, $3, $4)",
                vec![
                    CameraArgument::Text(controller.to_owned()),
                    CameraArgument::Json(serde_json::to_value(composition)?),
                    CameraArgument::Text(sha256),
                ],
            ),
        }
    }

    pub(in crate::serve) fn current_robot(&self, controller: &str) -> Result<Option<RobotRecord>> {
        match self {
            Self::Local(directory) => current_local(directory, controller),
            Self::Postgres(database) => database.optional_query(
                "SELECT rua_configuration.current_robot($1, $2)",
                vec![CameraArgument::Text(controller.to_owned())],
            ),
        }
    }

    pub(in crate::serve) fn read_robot(&self, id: &RobotId) -> Result<Option<RobotRecord>> {
        match self {
            Self::Local(directory) => read_local(directory, id),
            Self::Postgres(database) => database.optional_query(
                "SELECT rua_configuration.read_robot($1, $2)",
                vec![CameraArgument::Text(id.to_string())],
            ),
        }
    }
}

#[cfg(test)]
#[test]
fn the_same_composition_keeps_its_robot_and_any_change_retires_it() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::Local(directory.path().to_owned());
    let composition = |pose: f64| -> Result<Composition> {
        Ok(serde_json::from_value(serde_json::json!({
            "host": {"kind": "stand_in"},
            "arms": {"left": {"base_pose": {"position_meters": [0.0, pose, 0.0]}}}
        }))?)
    };
    let first = store.record_robot("pair", &composition(0.2)?)?;
    assert_eq!(store.record_robot("pair", &composition(0.2)?)?.id, first.id);
    let second = store.record_robot("pair", &composition(0.3)?)?;
    assert_ne!(second.id, first.id);
    let reverted = store.record_robot("pair", &composition(0.2)?)?;
    assert_ne!(reverted.id, first.id);
    assert_eq!(reverted.composition_sha256, first.composition_sha256);
    let retired = store
        .read_robot(&first.id)?
        .context("Missing the first robot")?;
    assert!(retired.retired_unix_millis.is_some());
    assert_eq!(
        store.current_robot("pair")?.map(|robot| robot.id),
        Some(reverted.id)
    );
    Ok(())
}
