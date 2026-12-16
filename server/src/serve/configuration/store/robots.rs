use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hebbian_contracts::{
    Composition, HostIdentity, RecordedRobotCorrection, RobotCorrectionRequest, RobotId,
    RobotRecord,
};
use sha2::{Digest, Sha256};

use super::{CameraArgument, Store, lock_group};

const ROBOT_DIRECTORY: &str = "robots";
const CURRENT_DIRECTORY: &str = "current";
const CORRECTIONS_FILE: &str = "corrections.jsonl";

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
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            successor_minted(directory, &record)?
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Some(record))
}

// WHY: The controller's pointer moves before the retirement marker is written.
// If a save stopped between them, the robot the pointer no longer names is
// retired from the moment its successor was minted.
fn successor_minted(directory: &Path, record: &RobotRecord) -> Result<Option<i64>> {
    let current = match std::fs::read_to_string(current_file(directory, &record.controller)) {
        Ok(current) => current,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let current = RobotId::try_from(current.trim().to_owned()).map_err(anyhow::Error::msg)?;
    if current == record.id {
        return Ok(None);
    }
    let successor: RobotRecord =
        serde_json::from_slice(&std::fs::read(record_file(directory, &current))?)?;
    Ok(Some(successor.minted_unix_millis))
}

fn current_local(directory: &Path, controller: &str) -> Result<Option<RobotRecord>> {
    let id = match std::fs::read_to_string(current_file(directory, controller)) {
        Ok(id) => RobotId::try_from(id.trim().to_owned()).map_err(anyhow::Error::msg)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    read_local(directory, &id)
}

// INVARIANT: Learning which board a robot already ran on is not a change to the
// robot. A reported board fills an unidentified host in place; any other
// difference is a different robot.
fn identifies_host(previous: &Composition, next: &Composition) -> bool {
    previous.host == HostIdentity::Unidentified
        && matches!(next.host, HostIdentity::Board { .. })
        && previous.arms == next.arms
        && previous.cameras == next.cameras
}

impl Store {
    // INVARIANT: Recording the same composition again keeps the robot. Any other
    // composition mints a new robot and retires the previous one.
    pub(in crate::serve) fn record_robot(
        &self,
        controller: &str,
        composition: &Composition,
        adopt: Option<&RobotId>,
    ) -> Result<RobotRecord> {
        let sha256 = composition_sha256(composition)?;
        match self {
            Self::Local(directory) => {
                let _lock = lock_group(directory, ROBOT_DIRECTORY)?;
                let previous = current_local(directory, controller)?;
                if let Some(current) = &previous
                    && current.composition_sha256.as_deref() == Some(sha256.as_str())
                {
                    return Ok(current.clone());
                }
                if let Some(current) = &previous
                    && current
                        .composition
                        .as_ref()
                        .is_some_and(|recorded| identifies_host(recorded, composition))
                {
                    let mut identified = current.clone();
                    identified.composition = Some(composition.clone());
                    identified.composition_sha256 = Some(sha256);
                    replace(
                        &record_file(directory, &identified.id),
                        &serde_json::to_vec_pretty(&identified)?,
                    )?;
                    return Ok(identified);
                }
                // WHY: Before compositions were recorded, the robot already had the
                // ID people use. The first record adopts it.
                let adopted = adopt
                    .filter(|_| previous.is_none())
                    .filter(|id| !record_file(directory, id).exists())
                    .cloned();
                let id = match adopted {
                    Some(id) => id,
                    None => RobotId::try_from(uuid::Uuid::new_v4().to_string())
                        .map_err(anyhow::Error::msg)?,
                };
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
                // INVARIANT: The pointer moves before the previous robot is marked
                // retired, so a stopped save never leaves the current robot retired.
                replace(&current_file(directory, controller), id.as_str().as_bytes())?;
                if let Some(previous) = previous {
                    match write_new(
                        &retired_file(directory, &previous.id),
                        minted.to_string().as_bytes(),
                    ) {
                        Ok(()) => {}
                        Err(error)
                            if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                                error.kind() == std::io::ErrorKind::AlreadyExists
                            }) => {}
                        Err(error) => return Err(error),
                    }
                }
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

    pub(in crate::serve) fn list_robots(&self) -> Result<Vec<RobotRecord>> {
        match self {
            Self::Local(directory) => {
                let folder = directory.join(ROBOT_DIRECTORY);
                let entries = match std::fs::read_dir(&folder) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Vec::new());
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut robots = Vec::new();
                for entry in entries {
                    let name = entry?.file_name();
                    let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
                        continue;
                    };
                    let id = RobotId::try_from(id.to_owned()).map_err(anyhow::Error::msg)?;
                    robots.extend(read_local(directory, &id)?);
                }
                robots.sort_by(|left, right| left.id.cmp(&right.id));
                Ok(robots)
            }
            Self::Postgres(database) => {
                database.camera_query("SELECT rua_configuration.list_robot_records($1)", vec![])
            }
        }
    }

    // INVARIANT: Corrections are only appended, never edited or removed.
    pub(in crate::serve) fn record_correction(
        &self,
        request: RobotCorrectionRequest,
    ) -> Result<RecordedRobotCorrection> {
        let recorded = RecordedRobotCorrection {
            id: uuid::Uuid::new_v4().to_string(),
            recorded_unix_millis: now_millis(),
            author: request.author,
            reason: request.reason,
            correction: request.correction,
        };
        match self {
            Self::Local(directory) => {
                let folder = directory.join(ROBOT_DIRECTORY);
                std::fs::create_dir_all(&folder)?;
                let _lock = lock_group(directory, "robot-corrections")?;
                let path = folder.join(CORRECTIONS_FILE);
                // INVARIANT: A write cut short is dropped before the next append,
                // so every line in the file is a complete correction.
                let complete = match std::fs::read(&path) {
                    Ok(bytes) => bytes
                        .iter()
                        .rposition(|byte| *byte == b'\n')
                        .map_or(0, |end| end + 1),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                    Err(error) => return Err(error.into()),
                };
                let mut line = serde_json::to_vec(&recorded)?;
                line.push(b'\n');
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(&path)?;
                file.set_len(u64::try_from(complete)?)?;
                std::io::Seek::seek(&mut file, std::io::SeekFrom::End(0))?;
                std::io::Write::write_all(&mut file, &line)?;
                file.sync_all()?;
                Ok(recorded)
            }
            Self::Postgres(database) => database.camera_query(
                "SELECT rua_configuration.record_robot_correction($1, $2)",
                vec![CameraArgument::Json(serde_json::to_value(&recorded)?)],
            ),
        }
    }

    pub(in crate::serve) fn list_corrections(&self) -> Result<Vec<RecordedRobotCorrection>> {
        match self {
            Self::Local(directory) => {
                let text = match std::fs::read_to_string(
                    directory.join(ROBOT_DIRECTORY).join(CORRECTIONS_FILE),
                ) {
                    Ok(text) => text,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Vec::new());
                    }
                    Err(error) => return Err(error.into()),
                };
                // WHY: A write cut short leaves at most one partial last line,
                // which was never acknowledged.
                let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
                let complete = if text.ends_with('\n') {
                    lines.len()
                } else {
                    lines.len().saturating_sub(1)
                };
                lines[..complete]
                    .iter()
                    .map(|line| Ok(serde_json::from_str(line)?))
                    .collect()
            }
            Self::Postgres(database) => database.camera_query(
                "SELECT rua_configuration.list_robot_corrections($1)",
                vec![],
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composition(host: &serde_json::Value, pose: f64) -> Result<Composition> {
        Ok(serde_json::from_value(serde_json::json!({
            "host": host,
            "arms": {"left": {"base_pose": {"position_meters": [0.0, pose, 0.0]}}}
        }))?)
    }

    #[test]
    fn the_same_composition_keeps_its_robot_and_any_change_retires_it() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::Local(directory.path().to_owned());
        let stand_in = || composition(&serde_json::json!({"kind": "stand_in"}), 0.2);
        let first = store.record_robot("pair", &stand_in()?, None)?;
        assert_eq!(store.record_robot("pair", &stand_in()?, None)?.id, first.id);
        let second = store.record_robot(
            "pair",
            &composition(&serde_json::json!({"kind": "stand_in"}), 0.3)?,
            None,
        )?;
        assert_ne!(second.id, first.id);
        let reverted = store.record_robot("pair", &stand_in()?, None)?;
        assert_ne!(
            reverted.id, first.id,
            "Undoing a change is still a new robot"
        );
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

    #[test]
    fn the_first_record_adopts_an_existing_id_and_a_reported_board_keeps_it() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::Local(directory.path().to_owned());
        let existing = RobotId::try_from("6a1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        let unidentified = composition(&serde_json::json!({"kind": "unidentified"}), 0.2)?;
        let adopted = store.record_robot("pair", &unidentified, Some(&existing))?;
        assert_eq!(adopted.id, existing);
        let board = |serial: &str| {
            composition(&serde_json::json!({"kind": "board", "serial": serial}), 0.2)
        };
        let identified = store.record_robot("pair", &board("100000003e2a9f1c")?, None)?;
        assert_eq!(
            identified.id, existing,
            "Learning the board is not a new robot"
        );
        assert!(
            store
                .read_robot(&existing)?
                .context("Missing robot")?
                .retired_unix_millis
                .is_none()
        );
        let moved = store.record_robot("pair", &board("100000003e2a9f1d")?, None)?;
        assert_ne!(moved.id, existing, "A different board is a different robot");
        Ok(())
    }

    #[test]
    fn a_save_stopped_before_marking_retirement_still_retires_and_can_continue() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::Local(directory.path().to_owned());
        let host = serde_json::json!({"kind": "stand_in"});
        let first = store.record_robot("pair", &composition(&host, 0.2)?, None)?;
        let second = store.record_robot("pair", &composition(&host, 0.3)?, None)?;
        std::fs::remove_file(retired_file(directory.path(), &first.id))?;
        let retired = store
            .read_robot(&first.id)?
            .context("Missing the first robot")?;
        assert_eq!(retired.retired_unix_millis, Some(second.minted_unix_millis));
        std::fs::write(retired_file(directory.path(), &second.id), b"1")?;
        let third = store.record_robot("pair", &composition(&host, 0.4)?, None)?;
        assert_eq!(
            store.current_robot("pair")?.map(|robot| robot.id),
            Some(third.id)
        );
        Ok(())
    }
}
