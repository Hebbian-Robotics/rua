use crate::database::{Connection, Row, params};
use anyhow::{Context, Result, ensure};
use hebbian_contracts::{
    ControllerFleet, ControllerProvisioning, ControllerProvisioningRevision, Identifier,
};

use super::{ConfigurationDenial, Store, approvals::Approval};
use crate::inventory::ControllerChange;

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

pub(super) fn next_revision(
    controller: &Identifier,
    current: Option<&ControllerProvisioningRevision>,
    expected: u64,
    change: ProvisioningChange<'_>,
) -> Result<Option<ControllerProvisioningRevision>, ConfigurationDenial> {
    let current_revision = current.map_or(0, |stored| stored.revision);
    if current_revision != expected {
        return Err(ConfigurationDenial::Stale);
    }
    if current.is_some_and(|stored| stored.retired_unix_millis.is_some()) {
        // INVARIANT: A retired controller never runs again; provision a new one.
        return Err(ConfigurationDenial::Occupied);
    }
    if let ProvisioningChange::Replace(provisioning) = change
        && provisioning.validate().is_err()
    {
        return Err(ConfigurationDenial::InvalidBinding);
    }
    let revision = current_revision
        .checked_add(1)
        .ok_or(ConfigurationDenial::Stale)?;
    Ok(match (change, current) {
        (ProvisioningChange::Replace(provisioning), Some(stored))
            if stored.provisioning == *provisioning =>
        {
            None
        }
        (ProvisioningChange::Replace(provisioning), _) => Some(ControllerProvisioningRevision {
            controller: controller.clone(),
            revision,
            provisioning: provisioning.clone(),
            retired_unix_millis: None,
        }),
        (ProvisioningChange::Retire { at_unix_millis }, Some(stored)) => {
            Some(ControllerProvisioningRevision {
                revision,
                retired_unix_millis: Some(at_unix_millis),
                ..stored.clone()
            })
        }
        (ProvisioningChange::Retire { .. }, None) => return Err(ConfigurationDenial::Stale),
    })
}

#[derive(Clone, Copy)]
pub(super) enum ProvisioningChange<'a> {
    Replace(&'a ControllerProvisioning),
    Retire { at_unix_millis: u64 },
}

fn decode_controller(row: Row<'_>) -> Result<ControllerProvisioningRevision> {
    let record: ControllerProvisioningRevision = serde_json::from_str(&row.get::<String>(1)?)?;
    ensure!(
        record.controller.as_str() == row.get::<String>(0)? && record.revision > 0,
        "Invalid controller record"
    );
    Ok(record)
}

pub(crate) fn active_adapter(
    connection: &Connection,
    serial: &hebbian_contracts::AdapterSerial,
) -> Result<bool> {
    let controllers = connection.query_all(
        "SELECT controller_id, record FROM rua_controllers",
        params![],
        decode_controller,
    )?;
    Ok(controllers.iter().any(|controller| {
        controller.retired_unix_millis.is_none()
            && controller
                .provisioning
                .control_groups
                .values()
                .any(|group| {
                    group.serial().is_some_and(|current| {
                        current.as_str().eq_ignore_ascii_case(serial.as_str())
                    })
                })
    }))
}

pub(crate) fn read_controller(
    connection: &Connection,
    controller: &Identifier,
) -> Result<Option<ControllerProvisioningRevision>> {
    connection.query_optional(
        "SELECT controller_id, record FROM rua_controllers WHERE controller_id = $1",
        params![controller.as_str()],
        decode_controller,
    )
}

fn write_controller(
    connection: &Connection,
    approval: Option<Approval<'_>>,
    controller: &Identifier,
    expected: u64,
    change: ProvisioningChange<'_>,
) -> Result<ControllerProvisioningRevision> {
    let current = read_controller(connection, controller)?;
    let next = next_revision(controller, current.as_ref(), expected, change)?;
    if let Some(approval) = approval {
        let change = match change {
            // WHY: Stored JSON may omit a default supplied by the typed record.
            // Consume the approval without rewriting the same assignment.
            ProvisioningChange::Replace(target) if next.is_none() => {
                ControllerChange::Confirm(target)
            }
            ProvisioningChange::Replace(target) => ControllerChange::Commit(target),
            ProvisioningChange::Retire { .. } => ControllerChange::Retire,
        };
        let approved = connection.with_postgres(async |transaction| {
            approval
                .policy
                .approve_controller(transaction, controller, expected, approval.proof, change)
                .await
        })?;
        ensure!(
            approved.controller == *controller && approved.revision > 0,
            "Invalid controller approval for {controller}"
        );
        return Ok(approved);
    }
    let Some(next) = next else {
        return current.context("Unchanged controller has a stored revision");
    };
    // INVARIANT: A replacement or retirement invalidates any unredeemed
    // enrollment code before the updated configuration becomes visible.
    if current.is_some() {
        connection.execute(
            "DELETE FROM rua_enrollment_codes WHERE controller_id = $1",
            params![controller.as_str()],
        )?;
    }
    connection.execute(
        "INSERT INTO rua_controllers (controller_id, record) VALUES ($1, $2)
         ON CONFLICT (controller_id) DO UPDATE SET record = excluded.record",
        params![controller.as_str(), serde_json::to_string(&next)?],
    )?;
    Ok(next)
}

// INVARIANT: Enrollment writes the controller and its workspace assignment in
// the same transaction, so the fleet can never observe an unassigned robot.
pub(crate) fn insert_controller(
    connection: &Connection,
    controller: &Identifier,
    provisioning: &ControllerProvisioning,
) -> Result<()> {
    let record = next_revision(
        controller,
        None,
        0,
        ProvisioningChange::Replace(provisioning),
    )?
    .context("A new controller must have a provisioning record")?;
    connection.execute(
        "INSERT INTO rua_controllers (controller_id, record) VALUES ($1, $2)",
        params![controller.as_str(), serde_json::to_string(&record)?],
    )?;
    Ok(())
}

impl Store {
    pub(in crate::serve::configuration) fn list_controllers(&self) -> Result<ControllerFleet> {
        self.database.read(|connection| {
            let controllers = connection.query_all(
                "SELECT controller_id, record FROM rua_controllers ORDER BY controller_id",
                params![],
                decode_controller,
            )?;
            // INVARIANT: Every change advances one revision, including retirement.
            // Retired records stay in the fleet, so the sum is the generation.
            let generation = controllers.iter().try_fold(0_u64, |generation, record| {
                generation
                    .checked_add(record.revision)
                    .context("Generation overflow")
            })?;
            Ok(ControllerFleet {
                generation,
                controllers,
            })
        })
    }

    pub(in crate::serve::configuration) fn read_controller(
        &self,
        controller: &Identifier,
    ) -> Result<Option<ControllerProvisioningRevision>> {
        self.database
            .read(|connection| read_controller(connection, controller))
    }

    pub(in crate::serve::configuration) fn commit_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        provisioning: &ControllerProvisioning,
        operator_proof: Option<&str>,
    ) -> Result<ControllerProvisioningRevision> {
        self.edit(operator_proof, |connection, approval| {
            write_controller(
                connection,
                approval,
                controller,
                expected,
                ProvisioningChange::Replace(provisioning),
            )
        })
    }

    pub(in crate::serve::configuration) fn retire_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ControllerProvisioningRevision> {
        self.edit(operator_proof, |connection, approval| {
            write_controller(
                connection,
                approval,
                controller,
                expected,
                ProvisioningChange::Retire {
                    at_unix_millis: now_millis(),
                },
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller_pairing::{pending_enrollment_code, seed_enrollment};
    use crate::database::Database;
    use crate::enrollment::EnrollmentDatabase;

    fn provisioning() -> ControllerProvisioning {
        serde_json::from_value(serde_json::json!({
            "deployment": {"mode": "stand_in"},
            "control_groups": {"left": {"source": "profile", "profile": "so101", "profile_control_group": "arm"}}
        }))
        .expect("valid provisioning")
    }

    #[test]
    fn replacing_a_controller_invalidates_its_pending_enrollment() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = Database::sqlite(&directory.path().join("rua.sqlite3"))?;
        let store = Store::from(database.clone());
        let controller = Identifier::try_from("bench".to_owned()).map_err(anyhow::Error::msg)?;
        let request = uuid::Uuid::new_v4();
        let mut assignment = provisioning();
        store.commit_controller(&controller, 0, &assignment, None)?;
        seed_enrollment(&database, controller.as_str(), request)?;
        store.commit_controller(&controller, 1, &assignment, None)?;
        let code = database
            .read(|connection| pending_enrollment_code(connection, controller.as_str(), request))?
            .context("An unchanged controller must retain its pending code")?;
        assignment.media_address = Some("127.0.0.1:9000".parse()?);
        store.commit_controller(&controller, 1, &assignment, None)?;
        assert!(!EnrollmentDatabase::from(database.clone()).redeem_pairing(
            controller.as_str(),
            code,
            "https://bench.example",
            None
        )?);
        Ok(())
    }

    #[test]
    fn controllers_are_versioned_retired_for_good_and_change_the_generation() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::from(Database::sqlite(&directory.path().join("rua.sqlite3"))?);
        let pair = Identifier::try_from("pair".to_owned()).map_err(anyhow::Error::msg)?;
        assert_eq!(store.list_controllers()?.generation, 0);

        let first = store.commit_controller(&pair, 0, &provisioning(), None)?;
        assert_eq!(first.revision, 1);
        assert_eq!(store.list_controllers()?.generation, 1);
        assert_eq!(
            store.commit_controller(&pair, 1, &provisioning(), None)?,
            first,
            "An unchanged commit is not a new revision"
        );
        assert_eq!(store.list_controllers()?.generation, 1);
        assert!(
            store
                .commit_controller(&pair, 0, &provisioning(), None)
                .is_err(),
            "A stale write is refused"
        );

        let retired = store.retire_controller(&pair, 1, None)?;
        assert!(retired.retired_unix_millis.is_some());
        assert_eq!(store.list_controllers()?.generation, 2);
        assert!(
            store
                .commit_controller(&pair, 2, &provisioning(), None)
                .is_err(),
            "A retired controller never runs again"
        );
        assert_eq!(store.read_controller(&pair)?, Some(retired));
        Ok(())
    }
}
