use crate::database::{Connection, params};
use anyhow::Result;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{ControllerDescriptor, RobotAlias};
use std::collections::BTreeMap;
use uuid::Uuid;

use super::super::{Actor, CatalogView, RobotIdentity, participant_error, use_database};
use super::{Backend, Catalog};

fn principal(actor: &Actor) -> (&str, &str) {
    match actor {
        Actor::Account {
            issuer, subject, ..
        }
        | Actor::ApiToken {
            issuer, subject, ..
        }
        | Actor::ConnectedApp {
            issuer, subject, ..
        } => (issuer, subject),
        Actor::Local => ("", ""),
    }
}

fn known_robots(database: &Connection) -> Result<BTreeMap<String, String>> {
    let rows = database.query_all(
        "SELECT controller_id, id FROM workspace_robots",
        params![],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(rows.into_iter().collect())
}

fn identity_changed(controller: &ControllerDescriptor, known: Option<&str>) -> bool {
    match (known, controller.robot_id.as_deref()) {
        (Some(previous), Some(current)) => previous != current,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

pub(super) fn identities_changed(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<bool> {
    if controllers.is_empty() {
        return Ok(false);
    }
    let known = known_robots(database)?;
    Ok(controllers.iter().any(|controller| {
        identity_changed(controller, known.get(&controller.id).map(String::as_str))
    }))
}

// INVARIANT: Every controller has one current robot ID. Without recorded robots
// the ID is minted once and survives workspace moves and alias changes. With
// recorded robots the controller reports its current robot; a different one
// retires the previous ID. Its aliases go with it, because an alias names one
// exact setup and never moves to a new robot on its own.
pub(super) fn ensure_identities(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<()> {
    // WHY: Another writer may have minted an ID since the initial read.
    let known = known_robots(database)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default();
    for controller in controllers {
        let previous = known.get(&controller.id).map(String::as_str);
        if !identity_changed(controller, previous) {
            continue;
        }
        let current = controller
            .robot_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        if let Some(previous) = previous {
            database.execute(
                "INSERT INTO retired_robots (id, controller_id, retired_unix_millis)
                 VALUES ($1, $2, $3) ON CONFLICT (id) DO NOTHING",
                params![previous, controller.id, now],
            )?;
            database.execute(
                "DELETE FROM robot_aliases WHERE robot_id = $1",
                params![previous],
            )?;
            database.execute(
                "UPDATE workspace_robots SET id = $1 WHERE controller_id = $2",
                params![current, controller.id],
            )?;
        } else {
            database.execute(
                "INSERT INTO workspace_robots (id, controller_id) VALUES ($1, $2)",
                params![current, controller.id],
            )?;
        }
    }
    Ok(())
}

pub(super) fn read_identities(
    database: &Connection,
    actor: &Actor,
    controllers: &[ControllerDescriptor],
    view: &CatalogView,
) -> Result<Vec<RobotIdentity>> {
    let (issuer, subject) = principal(actor);
    let mut identities = Vec::new();
    for controller in controllers {
        let Some(workspace) = view.controller_workspace(controller) else {
            continue;
        };
        let Some((id, location_name, alias)) = database.query_optional(
            "SELECT r.id, e.name, a.alias FROM workspace_robots r
             LEFT JOIN robot_enrollments e ON r.controller_id = e.controller_id AND e.workspace_id = $1
             LEFT JOIN robot_aliases a ON r.id = a.robot_id AND a.workspace_id = $1
                AND a.issuer = $2 AND a.subject = $3
             WHERE r.controller_id = $4",
            params![workspace, issuer, subject, controller.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )? else {
            continue;
        };
        identities.push(RobotIdentity {
            id,
            controller_id: controller.id.clone(),
            workspace_id: workspace.to_owned(),
            alias,
            location_name,
        });
    }
    Ok(identities)
}

impl Catalog {
    pub(in super::super) async fn set_alias(
        &self,
        actor: Actor,
        controllers: Vec<ControllerDescriptor>,
        workspace: Uuid,
        robot_id: Uuid,
        alias: String,
    ) -> Response {
        let database = match &self.0 {
            Backend::External(catalog) => {
                return catalog.set_alias(&actor, workspace, robot_id, alias).await;
            }
            Backend::BuiltIn(database) => database.clone(),
        };
        use_database(database, move |database| {
            let workspace = workspace.to_string();
            let robot_id = robot_id.to_string();
            let view = super::local_view(database, &actor, &controllers)?;
            if !view
                .robots
                .iter()
                .any(|robot| robot.id == robot_id && robot.workspace_id == workspace)
            {
                return Ok(participant_error(StatusCode::NOT_FOUND, "Robot unavailable"));
            }
            let (issuer, subject) = principal(&actor);
            let conflict: bool = database.query_row(
                "SELECT EXISTS(SELECT 1 FROM robot_aliases WHERE workspace_id = $1 AND issuer = $2
                 AND subject = $3 AND alias = $4 AND robot_id <> $5)",
                params![workspace, issuer, subject, alias, robot_id],
                |row| row.get(0),
            )?;
            if conflict {
                return Ok(participant_error(StatusCode::CONFLICT, "Choose a different robot alias"));
            }
            database.execute(
                "INSERT INTO robot_aliases (workspace_id, robot_id, issuer, subject, alias)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (workspace_id, robot_id, issuer, subject) DO UPDATE SET alias = excluded.alias",
                params![workspace, robot_id, issuer, subject, alias],
            )?;
            Ok(Json(RobotAlias { robot_id, alias }).into_response())
        })
        .await
    }
}
