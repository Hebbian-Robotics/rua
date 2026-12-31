use crate::database::{Connection, Row, params};
use anyhow::{Result, ensure};
use hebbian_contracts::{
    Composition, HostIdentity, RecordedRobotCorrection, RobotCorrectionRequest, RobotId,
    RobotRecord,
};
use sha2::{Digest, Sha256};

use super::Store;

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

fn decode_robot(row: Row<'_>) -> Result<RobotRecord> {
    let mut record: RobotRecord = serde_json::from_str(&row.get::<String>(2)?)?;
    ensure!(
        record.id.as_str() == row.get::<String>(0)? && record.controller == row.get::<String>(1)?,
        "Invalid robot record"
    );
    record.retired_unix_millis = row.get(3)?;
    Ok(record)
}

fn read_record(connection: &Connection, id: &RobotId) -> Result<Option<RobotRecord>> {
    connection.query_optional(
        "SELECT id, controller_id, record, retired_unix_millis FROM rua_robot_records WHERE id = $1",
        params![id.as_str()],
        decode_robot,
    )
}

fn current_record(connection: &Connection, controller: &str) -> Result<Option<RobotRecord>> {
    connection.query_optional(
        "SELECT id, controller_id, record, retired_unix_millis FROM rua_robot_records
         WHERE controller_id = $1 AND retired_unix_millis IS NULL",
        params![controller],
        decode_robot,
    )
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

fn record_composition(
    connection: &Connection,
    controller: &str,
    composition: &Composition,
    sha256: String,
    adopt: Option<&RobotId>,
) -> Result<RobotRecord> {
    let minted = now_millis();
    let id = if let Some(mut current) = current_record(connection, controller)? {
        if current.composition_sha256.as_deref() == Some(sha256.as_str()) {
            return Ok(current);
        }
        if current
            .composition
            .as_ref()
            .is_some_and(|recorded| identifies_host(recorded, composition))
        {
            current.composition = Some(composition.clone());
            current.composition_sha256 = Some(sha256);
            connection.execute(
                "UPDATE rua_robot_records SET record = $1 WHERE id = $2",
                params![serde_json::to_string(&current)?, current.id.as_str()],
            )?;
            return Ok(current);
        }
        // INVARIANT: Retirement and replacement are one transaction. The partial
        // unique index permits one current robot per controller.
        connection.execute(
            "UPDATE rua_robot_records SET retired_unix_millis = $1 WHERE id = $2",
            params![minted, current.id.as_str()],
        )?;
        None
    } else {
        // WHY: The first recorded composition adopts the robot ID already
        // visible to workspace members. A retired ID can never be reused.
        match adopt {
            Some(id) if read_record(connection, id)?.is_none() => Some(id.clone()),
            _ => None,
        }
    };
    let record = RobotRecord {
        id: match id {
            Some(id) => id,
            None => {
                RobotId::try_from(uuid::Uuid::new_v4().to_string()).map_err(anyhow::Error::msg)?
            }
        },
        controller: controller.to_owned(),
        composition: Some(composition.clone()),
        composition_sha256: Some(sha256),
        minted_unix_millis: minted,
        retired_unix_millis: None,
    };
    connection.execute(
        "INSERT INTO rua_robot_records (id, controller_id, record) VALUES ($1, $2, $3)",
        params![
            record.id.as_str(),
            controller,
            serde_json::to_string(&record)?
        ],
    )?;
    Ok(record)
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
            Self::BuiltIn(database) => database.write(|connection| {
                record_composition(connection, controller, composition, sha256, adopt)
            }),
            Self::Hosted(database) => database.record_robot(controller, composition, sha256),
        }
    }

    pub(in crate::serve) fn current_robot(&self, controller: &str) -> Result<Option<RobotRecord>> {
        match self {
            Self::BuiltIn(database) => {
                database.read(|connection| current_record(connection, controller))
            }
            Self::Hosted(database) => database.current_robot(controller),
        }
    }

    pub(in crate::serve) fn read_robot(&self, id: &RobotId) -> Result<Option<RobotRecord>> {
        match self {
            Self::BuiltIn(database) => database.read(|connection| read_record(connection, id)),
            Self::Hosted(database) => database.read_robot(id),
        }
    }

    pub(in crate::serve) fn list_robots(&self) -> Result<Vec<RobotRecord>> {
        match self {
            Self::BuiltIn(database) => database.read(|connection| {
                connection.query_all(
                    "SELECT id, controller_id, record, retired_unix_millis FROM rua_robot_records ORDER BY id",
                    params![],
                    decode_robot,
                )
            }),
            Self::Hosted(database) => database.list_robots(),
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
            Self::BuiltIn(database) => database.write(|connection| {
                // WHY: Corrections in the same millisecond still need a stable
                // order. Serialized writers assign a position at commit time.
                connection.execute(
                    "INSERT INTO rua_robot_corrections (position, record)
                     SELECT COALESCE(MAX(position), 0) + 1, $1 FROM rua_robot_corrections",
                    params![serde_json::to_string(&recorded)?],
                )?;
                Ok(recorded)
            }),
            Self::Hosted(database) => database.record_correction(&recorded),
        }
    }

    pub(in crate::serve) fn list_corrections(&self) -> Result<Vec<RecordedRobotCorrection>> {
        match self {
            Self::BuiltIn(database) => database.read(|connection| {
                connection.query_all(
                    "SELECT record FROM rua_robot_corrections ORDER BY position",
                    params![],
                    |row| Ok(serde_json::from_str(&row.get::<String>(0)?)?),
                )
            }),
            Self::Hosted(database) => database.list_corrections(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use anyhow::Context;

    fn composition(host: &serde_json::Value, pose: f64) -> Result<Composition> {
        Ok(serde_json::from_value(serde_json::json!({
            "host": host,
            "arms": {"left": {"base_pose": {"position_meters": [0.0, pose, 0.0]}}}
        }))?)
    }

    #[test]
    fn the_same_composition_keeps_its_robot_and_any_change_retires_it() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::BuiltIn(Database::sqlite(&directory.path().join("rua.sqlite3"))?);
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
        let store = Store::BuiltIn(Database::sqlite(&directory.path().join("rua.sqlite3"))?);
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
    fn restarting_preserves_retirement_and_never_reuses_an_adopted_id() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rua.sqlite3");
        let store = Store::BuiltIn(Database::sqlite(&path)?);
        let host = serde_json::json!({"kind": "stand_in"});
        let first = store.record_robot("pair", &composition(&host, 0.2)?, None)?;
        let second = store.record_robot("pair", &composition(&host, 0.3)?, None)?;
        drop(store);
        let restarted = Store::BuiltIn(Database::sqlite(&path)?);
        let retired = restarted
            .read_robot(&first.id)?
            .context("Missing the first robot")?;
        assert_eq!(retired.retired_unix_millis, Some(second.minted_unix_millis));
        let other = restarted.record_robot("other", &composition(&host, 0.2)?, Some(&first.id))?;
        assert_ne!(other.id, first.id);
        assert_eq!(restarted.current_robot("pair")?, Some(second));
        assert_eq!(restarted.read_robot(&first.id)?, Some(retired));
        Ok(())
    }
}
