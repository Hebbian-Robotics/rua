use std::sync::Arc;
use std::time::Duration;

use crate::database::{Connection, params};
use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::{Extension, Json};
use hebbian_contracts::{Identifier, RobotEnrollment, RobotEnrollmentRequest, WorkspaceRole};
use uuid::Uuid;

use super::{Actor, Workspaces, run_database_operation, visible_workspaces};
use crate::controller_pairing::{issue_enrollment_code, pending_enrollment_code};
use crate::run::{Management, enrollment::EnrollmentPool};
use crate::web_types::{Refusal, refusal};

struct Allocation {
    controller: Identifier,
    endpoint: String,
    workspace: String,
}

fn unavailable(error: &anyhow::Error) -> Refusal {
    tracing::warn!(%error, "Robot enrollment failed");
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "Robot enrollment unavailable",
    )
}

fn conflict() -> Refusal {
    refusal(
        StatusCode::CONFLICT,
        "This enrollment is no longer available",
    )
}

fn forbidden() -> Refusal {
    refusal(
        StatusCode::FORBIDDEN,
        "A workspace administrator must add the robot",
    )
}

fn administrator(database: &Connection, actor: &Actor, workspace: &str) -> Result<bool> {
    Ok(visible_workspaces(database, actor)?
        .iter()
        .any(|membership| {
            membership.workspace.id == workspace && matches!(membership.role, WorkspaceRole::Admin)
        }))
}

fn reserve(
    database: &Connection,
    actor: &Actor,
    pool: &EnrollmentPool,
    request: &RobotEnrollmentRequest,
) -> Result<Result<Allocation, Refusal>> {
    let (issuer, subject) = match actor {
        Actor::Account {
            issuer, subject, ..
        } => (issuer.as_str(), subject.as_str()),
        Actor::Local => ("", ""),
        Actor::ApiToken { .. } | Actor::ConnectedApp { .. } => return Ok(Err(forbidden())),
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
        return Ok(Err(forbidden()));
    };
    if workspaces.next().is_some() {
        return Ok(Err(refusal(
            StatusCode::BAD_REQUEST,
            "Choose a workspace with --workspace",
        )));
    }

    let name = request.name.as_str();
    let request_id = request.request_id.to_string();
    let previous = database.query_optional(
        "SELECT controller_id, endpoint FROM robot_enrollments
         WHERE workspace_id = $1 AND lower(name) = lower($2) AND request_id = $3 AND issuer = $4 AND subject = $5",
        params![workspace, name, request_id, issuer, subject],
        |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
    )?;
    let mut slots = pool.slots.iter().filter(|slot| {
        slot.workspace_id
            .is_none_or(|id| id.to_string() == workspace)
    });
    if let Some((controller, endpoint)) = previous {
        let controller = Identifier::try_from(controller).map_err(anyhow::Error::msg)?;
        let Some(slot) = slots.find(|slot| slot.endpoint == endpoint) else {
            return Ok(Err(conflict()));
        };
        let expected = slot.provisioning(controller.as_str())?;
        if !crate::serve::read_controller(database, &controller)?.is_some_and(|record| {
            record.revision == 1
                && record.retired_unix_millis.is_none()
                && record.provisioning == expected
        }) || pending_enrollment_code(database, controller.as_str(), request.request_id)?
            .is_none()
        {
            return Ok(Err(conflict()));
        }
        return Ok(Ok(Allocation {
            controller,
            endpoint,
            workspace,
        }));
    }

    let occupied =
        database.query_all("SELECT endpoint FROM robot_enrollments", params![], |row| {
            row.get::<String>(0)
        })?;
    let Some(slot) = slots.find(|slot| !occupied.contains(&slot.endpoint)) else {
        return Ok(Err(refusal(
            StatusCode::CONFLICT,
            "No enrollment listener is available in this workspace",
        )));
    };
    let controller =
        Identifier::try_from(Uuid::new_v4().to_string()).map_err(anyhow::Error::msg)?;
    let provisioning = slot.provisioning(controller.as_str())?;
    // INVARIANT: A controller, its workspace and its single-use credential
    // become visible to the fleet together, including across restarts.
    if database.execute(
        "INSERT INTO robot_enrollments (controller_id, workspace_id, name, endpoint, request_id, issuer, subject, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING",
        params![controller.as_str(), workspace, name, slot.endpoint, request_id, issuer, subject, super::unix_seconds()?],
    )? == 0 {
        return Ok(Err(conflict()));
    }
    database.execute(
        "INSERT INTO arm_assignments (arm_id, workspace_id) VALUES ($1, $2)",
        params![controller.as_str(), workspace],
    )?;
    crate::serve::insert_controller(database, &controller, &provisioning)?;
    issue_enrollment_code(database, controller.as_str())?;
    Ok(Ok(Allocation {
        controller,
        endpoint: slot.endpoint.clone(),
        workspace,
    }))
}

pub(super) async fn enroll(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Extension(store): Extension<Arc<dyn Management>>,
    Json(request): Json<RobotEnrollmentRequest>,
) -> Result<Json<RobotEnrollment>, Refusal> {
    let Some(database) = state.catalog.builtin_database() else {
        return Err(refusal(
            StatusCode::NOT_FOUND,
            "Self-service enrollment is disabled on this server",
        ));
    };
    // WHY: Every client treats a UUID selector as a robot ID before matching names.
    if Uuid::parse_str(request.name.as_str()).is_ok() {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "Choose a robot name that cannot be mistaken for a UUID",
        ));
    }
    if request.request_id.get_version() != Some(uuid::Version::Random) {
        return Err(refusal(StatusCode::BAD_REQUEST, "Use a random request ID"));
    }
    let name = request.name.clone();
    let request_id = request.request_id;
    let allocation = run_database_operation(database.clone(), {
        let actor = actor.clone();
        move |database| {
            let pool = store
                .enrollment()
                .context("Missing enrollment configuration")?;
            reserve(database, &actor, pool, &request)
        }
    })
    .await
    .map_err(|error| unavailable(&error))??;

    tokio::time::timeout(Duration::from_secs(10), async {
        while state
            .directory
            .group(allocation.controller.as_str())
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Controller is not ready. Retry the same enrollment.",
        )
    })?;

    super::read_database(database, move |database| {
        if !administrator(database, &actor, &allocation.workspace)? {
            return Ok(Err(forbidden()));
        }
        let assigned = database.query_row(
            "SELECT EXISTS(SELECT 1 FROM arm_assignments WHERE arm_id = $1 AND workspace_id = $2)",
            params![allocation.controller.as_str(), allocation.workspace],
            |row| row.get::<bool>(0),
        )?;
        if !assigned {
            return Ok(Err(conflict()));
        }
        let Some(pairing_code) =
            pending_enrollment_code(database, allocation.controller.as_str(), request_id)?
        else {
            return Ok(Err(conflict()));
        };
        Ok(Ok(Json(RobotEnrollment {
            name,
            endpoint: allocation.endpoint,
            pairing_code,
        })))
    })
    .await
    .map_err(|error| unavailable(&error))?
}
