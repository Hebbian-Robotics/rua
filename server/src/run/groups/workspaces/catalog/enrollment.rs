use anyhow::Result;
use hebbian_contracts::{Identifier, RobotEnrollmentRequest, WorkspaceRole};
use uuid::Uuid;

use super::{Actor, visible_workspaces};
use crate::controller_pairing::{
    enrollment_cutoff, issue_enrollment_code, pending_enrollment_code,
};
use crate::database::{Connection, params};
use crate::enrollment::{
    Allocation, EnrollmentDatabase, EnrollmentDenial, EnrollmentSlot, Reservation,
};

impl EnrollmentDatabase {
    fn transaction<T>(
        &self,
        actor: Option<&Actor>,
        operation: impl FnOnce(&Connection<'_>) -> Result<T>,
    ) -> Result<T> {
        self.database.write(|connection| {
            if let Some(namespace) = &self.namespace {
                // INVARIANT: The inventory login and deployment must match.
                // The restricted views expose only the caller's eligible workspaces.
                let (issuer, subject) = actor.and_then(Actor::principal).unwrap_or_default();
                connection.query_row(
                    "SELECT rua_enrollment.authorize($1, $2, $3)",
                    params![namespace, issuer, subject],
                    |_| Ok(()),
                )?;
                connection.execute(
                    "SET LOCAL search_path TO rua_enrollment, pg_temp",
                    params![],
                )?;
            }
            operation(connection)
        })
    }

    pub(crate) fn reserve(
        &self,
        actor: &Actor,
        slots: &[EnrollmentSlot],
        request: &RobotEnrollmentRequest,
    ) -> Result<Reservation> {
        let reservation = self.transaction(Some(actor), |connection| {
            reserve_controller(connection, actor, slots, request)
        });
        // WHY: An inventory constraint can reject the write after slot selection.
        // Let the transaction roll back before turning it into a client refusal.
        match reservation {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                let code = error
                    .downcast_ref::<sqlx_core::Error>()
                    .and_then(sqlx_core::Error::as_database_error)
                    .and_then(sqlx_core::error::DatabaseError::code);
                match code.as_deref() {
                    Some("23505" | "22023") => Ok(Reservation::denied(EnrollmentDenial::Conflict)),
                    Some("42501") => Ok(Reservation::denied(EnrollmentDenial::Forbidden)),
                    _ => Err(error),
                }
            }
        }
    }

    pub(crate) fn pending_pairing(
        &self,
        actor: &Actor,
        allocation: &Allocation,
        request: Uuid,
    ) -> Result<Option<Uuid>> {
        self.transaction(Some(actor), |connection| {
            if !administrator(connection, actor, &allocation.workspace)? {
                return Ok(None);
            }
            let controller = allocation.controller.as_str();
            let assigned = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM arm_assignments WHERE arm_id = $1 AND workspace_id = $2)",
                params![controller, allocation.workspace],
                |row| row.get::<bool>(0),
            )?;
            if !assigned {
                return Ok(None);
            }
            pending_enrollment_code(connection, controller, request)
        })
    }

    pub(crate) fn redeem_pairing(
        &self,
        controller: &str,
        code: Uuid,
        endpoint: &str,
        workspace: Option<Uuid>,
    ) -> Result<bool> {
        // INVARIANT: Check the listener's current scope, assignment and code
        // lifetime in the same transaction that consumes the credential.
        let workspace = workspace.map_or_default(|id| id.to_string());
        self.transaction(None, |connection| {
            Ok(connection.execute(
                "DELETE FROM rua_enrollment_codes WHERE controller_id = $1 AND code = $2
                 AND EXISTS (
                     SELECT 1 FROM robot_enrollments e JOIN arm_assignments a
                     ON a.arm_id = e.controller_id AND a.workspace_id = e.workspace_id
                     WHERE e.controller_id = $1 AND e.created_at > $3 AND e.endpoint = $4
                       AND ($5 = '' OR e.workspace_id = $5)
                 )",
                params![
                    controller,
                    code.to_string(),
                    enrollment_cutoff()?,
                    endpoint,
                    workspace
                ],
            )? == 1)
        })
    }
}

fn administrator(database: &Connection, actor: &Actor, workspace: &str) -> Result<bool> {
    Ok(visible_workspaces(database, actor)?
        .iter()
        .any(|membership| {
            membership.workspace.id == workspace && matches!(membership.role, WorkspaceRole::Admin)
        }))
}

fn reserve_controller(
    database: &Connection,
    actor: &Actor,
    slots: &[EnrollmentSlot],
    request: &RobotEnrollmentRequest,
) -> Result<Reservation> {
    let (issuer, subject) = match actor {
        Actor::Account {
            issuer, subject, ..
        } => (issuer.as_str(), subject.as_str()),
        Actor::Local => ("", ""),
        Actor::ApiToken { .. } | Actor::ConnectedApp { .. } => {
            return Ok(Reservation::denied(EnrollmentDenial::Forbidden));
        }
    };
    let mut workspaces = visible_workspaces(database, actor)?
        .into_iter()
        .filter(|membership| matches!(membership.role, WorkspaceRole::Admin))
        .map(|membership| membership.workspace.id)
        .filter(|id| {
            request
                .workspace_id
                .is_none_or(|workspace| workspace.to_string() == *id)
        });
    let Some(workspace) = workspaces.next() else {
        return Ok(Reservation::denied(EnrollmentDenial::Forbidden));
    };
    if workspaces.next().is_some() {
        return Ok(Reservation::denied(EnrollmentDenial::Ambiguous));
    }

    let name = request.name.as_str();
    let request_id = request.request_id.to_string();
    let previous = database.query_optional(
        "SELECT controller_id, endpoint FROM robot_enrollments
         WHERE workspace_id = $1 AND lower(name) = lower($2) AND request_id = $3 AND issuer = $4 AND subject = $5",
        params![workspace, name, request_id, issuer, subject],
        |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
    )?;
    let mut slots = slots.iter().filter(|slot| {
        (request.so101.is_none() || slot.allow_so101)
            && slot
                .workspace_id
                .is_none_or(|id| id.to_string() == workspace)
    });
    if let Some((controller, endpoint)) = previous {
        let controller = Identifier::try_from(controller).map_err(anyhow::Error::msg)?;
        let Some(slot) = slots.find(|slot| slot.endpoint == endpoint) else {
            return Ok(Reservation::denied(EnrollmentDenial::Conflict));
        };
        let expected = slot.provisioning(controller.as_str(), request.so101.as_ref())?;
        if !crate::serve::read_controller(database, &controller)?.is_some_and(|record| {
            record.revision == 1
                && record.retired_unix_millis.is_none()
                && record.provisioning == expected
        }) || pending_enrollment_code(database, controller.as_str(), request.request_id)?
            .is_none()
        {
            return Ok(Reservation::denied(EnrollmentDenial::Conflict));
        }
        return Ok(Reservation::Reserved(Allocation {
            controller,
            endpoint,
            workspace,
        }));
    }

    if let Some(arm) = &request.so101
        && crate::serve::active_adapter(database, &arm.serial)?
    {
        return Ok(Reservation::denied(EnrollmentDenial::Conflict));
    }
    let occupied =
        database.query_all("SELECT endpoint FROM robot_enrollments", params![], |row| {
            row.get::<String>(0)
        })?;
    let Some(slot) = slots.find(|slot| !occupied.contains(&slot.endpoint)) else {
        return Ok(Reservation::denied(EnrollmentDenial::Capacity));
    };
    let controller =
        Identifier::try_from(Uuid::new_v4().to_string()).map_err(anyhow::Error::msg)?;
    let provisioning = slot.provisioning(controller.as_str(), request.so101.as_ref())?;
    // INVARIANT: A controller, its workspace and its single-use credential
    // become visible to the fleet together, including across restarts.
    if database.execute(
        "INSERT INTO robot_enrollments (controller_id, workspace_id, name, endpoint, request_id, issuer, subject, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING",
        params![controller.as_str(), workspace, name, slot.endpoint, request_id, issuer, subject, super::super::unix_seconds()?],
    )? == 0 {
        return Ok(Reservation::denied(EnrollmentDenial::Conflict));
    }
    database.execute(
        "INSERT INTO arm_assignments (arm_id, workspace_id) VALUES ($1, $2)",
        params![controller.as_str(), workspace],
    )?;
    crate::serve::insert_controller(database, &controller, &provisioning)?;
    issue_enrollment_code(database, controller.as_str())?;
    Ok(Reservation::Reserved(Allocation {
        controller,
        endpoint: slot.endpoint.clone(),
        workspace,
    }))
}
