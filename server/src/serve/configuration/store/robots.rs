use crate::database::{Connection, InventoryAuthority, Row, params};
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
) -> Result<RobotRecord> {
    // INVARIANT: Adopt the catalog ID inside the write transaction, including
    // a fresh assignment after regrouping. A retired ID is never reused, even
    // if the workspace still points at it until the next discovery request.
    let assigned = connection.query_optional(
        "SELECT id FROM workspace_robots robot WHERE controller_id = $1
         AND NOT EXISTS (SELECT 1 FROM rua_robot_records history WHERE history.id = robot.id)",
        params![controller],
        |row| RobotId::try_from(row.get::<String>(0)?).map_err(anyhow::Error::msg),
    )?;
    let minted = now_millis();
    if let Some(mut current) = current_record(connection, controller)? {
        if assigned.is_none() && current.composition_sha256.as_deref() == Some(sha256.as_str()) {
            return Ok(current);
        }
        // WHY: An assignment without a composition already identifies this
        // robot, just like one that still needs its board identified.
        if assigned.is_none()
            && current
                .composition
                .as_ref()
                .is_none_or(|recorded| identifies_host(recorded, composition))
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
    }
    let record = RobotRecord {
        id: match assigned {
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
    ) -> Result<RobotRecord> {
        let sha256 = composition_sha256(composition)?;
        self.database.write(|connection| {
            if let InventoryAuthority::Provisioned(policy) = self.database.inventory_authority()? {
                // WHY: Inventory operators can regroup controllers independently
                // of the server. Lock their assignment before reading the ID.
                connection.with_postgres(async |transaction| {
                    policy.lock_robot(transaction, controller).await
                })?;
            }
            record_composition(connection, controller, composition, sha256)
        })
    }

    pub(in crate::serve) fn current_robot(&self, controller: &str) -> Result<Option<RobotRecord>> {
        self.database
            .read(|connection| current_record(connection, controller))
    }

    pub(in crate::serve) fn read_robot(&self, id: &RobotId) -> Result<Option<RobotRecord>> {
        self.database.read(|connection| read_record(connection, id))
    }

    pub(in crate::serve) fn list_robots(&self) -> Result<Vec<RobotRecord>> {
        self.database.read(|connection| {
            connection.query_all(
                "SELECT id, controller_id, record, retired_unix_millis FROM rua_robot_records ORDER BY id",
                params![],
                decode_robot,
            )
        })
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
        self.database.write(|connection| {
            // WHY: Corrections in the same millisecond still need a stable
            // order. Serialized writers assign a position at commit time.
            connection.execute(
                "INSERT INTO rua_robot_corrections (position, record)
                 SELECT COALESCE(MAX(position), 0) + 1, $1 FROM rua_robot_corrections",
                params![serde_json::to_string(&recorded)?],
            )?;
            Ok(recorded)
        })
    }

    pub(in crate::serve) fn list_corrections(&self) -> Result<Vec<RecordedRobotCorrection>> {
        self.database.read(|connection| {
            connection.query_all(
                "SELECT record FROM rua_robot_corrections ORDER BY position",
                params![],
                |row| Ok(serde_json::from_str(&row.get::<String>(0)?)?),
            )
        })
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
        let store = Store::from(Database::sqlite(&directory.path().join("rua.sqlite3"))?);
        let stand_in = || composition(&serde_json::json!({"kind": "stand_in"}), 0.2);
        let first = store.record_robot("pair", &stand_in()?)?;
        assert_eq!(store.record_robot("pair", &stand_in()?)?.id, first.id);
        let second = store.record_robot(
            "pair",
            &composition(&serde_json::json!({"kind": "stand_in"}), 0.3)?,
        )?;
        assert_ne!(second.id, first.id);
        let reverted = store.record_robot("pair", &stand_in()?)?;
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
        let store = Store::from(Database::sqlite(&directory.path().join("rua.sqlite3"))?);
        let existing = RobotId::try_from("6a1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f".to_owned())
            .map_err(anyhow::Error::msg)?;
        let unidentified = composition(&serde_json::json!({"kind": "unidentified"}), 0.2)?;
        store.database.write(|connection| {
            connection.execute(
                "INSERT INTO workspace_robots (id, controller_id) VALUES ($1, 'pair')",
                params![existing.as_str()],
            )?;
            Ok(())
        })?;
        let adopted = store.record_robot("pair", &unidentified)?;
        assert_eq!(adopted.id, existing);
        let board = |serial: &str| {
            composition(&serde_json::json!({"kind": "board", "serial": serial}), 0.2)
        };
        let identified = store.record_robot("pair", &board("100000003e2a9f1c")?)?;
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
        let moved = store.record_robot("pair", &board("100000003e2a9f1d")?)?;
        assert_ne!(moved.id, existing, "A different board is a different robot");
        Ok(())
    }

    #[test]
    fn regrouping_replaces_a_legacy_identity_even_with_unchanged_composition() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::from(Database::sqlite(&directory.path().join("rua.sqlite3"))?);
        let original = "02a016cb-0744-40fd-bc15-1e61f87999bf";
        let replacement = "01e1a7de-51cc-48d7-924e-fdfd4b606267";
        let legacy = serde_json::json!({
            "id": original, "controller": "pair", "composition": null, "minted_unix_millis": 5
        });
        store.database.write(|connection| {
            connection.execute(
                "INSERT INTO workspace_robots (id, controller_id) VALUES ($1, 'pair')",
                params![original],
            )?;
            connection.execute(
                "INSERT INTO rua_robot_records (id, controller_id, record) VALUES ($1, 'pair', $2)",
                params![original, legacy.to_string()],
            )?;
            Ok(())
        })?;
        let installed = composition(&serde_json::json!({"kind": "stand_in"}), 0.2)?;
        let first = store.record_robot("pair", &installed)?;
        assert_eq!(first.id.as_str(), original);
        assert_eq!(first.minted_unix_millis, 5);
        store.database.write(|connection| {
            connection.execute(
                "UPDATE workspace_robots SET id = $1 WHERE controller_id = 'pair'",
                params![replacement],
            )?;
            Ok(())
        })?;
        let regrouped = store.record_robot("pair", &installed)?;
        assert_eq!(regrouped.id.as_str(), replacement);
        let retired = store.read_robot(&first.id)?.context("Missing original")?;
        assert_eq!(retired.composition, Some(installed));
        assert_eq!(
            retired.retired_unix_millis,
            Some(regrouped.minted_unix_millis)
        );
        Ok(())
    }

    #[test]
    fn restarting_preserves_retirement_and_never_reuses_an_adopted_id() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rua.sqlite3");
        let store = Store::from(Database::sqlite(&path)?);
        let host = serde_json::json!({"kind": "stand_in"});
        let first = store.record_robot("pair", &composition(&host, 0.2)?)?;
        let second = store.record_robot("pair", &composition(&host, 0.3)?)?;
        drop(store);
        let restarted = Store::from(Database::sqlite(&path)?);
        let retired = restarted
            .read_robot(&first.id)?
            .context("Missing the first robot")?;
        assert_eq!(retired.retired_unix_millis, Some(second.minted_unix_millis));
        restarted.database.write(|connection| {
            connection.execute(
                "INSERT INTO workspace_robots (id, controller_id) VALUES ($1, 'other')",
                params![first.id.as_str()],
            )?;
            Ok(())
        })?;
        let other = restarted.record_robot("other", &composition(&host, 0.2)?)?;
        assert_ne!(other.id, first.id);
        assert_eq!(restarted.current_robot("pair")?, Some(second));
        assert_eq!(restarted.read_robot(&first.id)?, Some(retired));
        Ok(())
    }
}
