use crate::database::{Connection, params};
use anyhow::Result;
use hebbian_contracts::ControllerDescriptor;
use std::collections::BTreeMap;
use uuid::Uuid;

use super::super::{Actor, CatalogControlGroup, CatalogView, DEFAULT_WORKSPACE, RobotIdentity};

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
    // INVARIANT: An inventory authority publishes its own current robot IDs.
    // Missing rows can mean revocation, so never replace them on discovery.
    if controllers.is_empty() || database.external_inventory() {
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

#[derive(Clone)]
struct Assignment {
    id: String,
    name: String,
    workspace_id: String,
}

pub(super) fn read_assignments(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<Vec<CatalogControlGroup>> {
    if controllers.is_empty() {
        return Ok(Vec::new());
    }
    // WHY: An inventory can bind a physical arm to a different role on
    // each controller. Otherwise the role itself identifies the arm.
    let external = database.external_inventory();
    let projection = if external {
        "SELECT controller_id, server_arm, arm_id, name, workspace_id FROM catalog_control_groups"
    } else {
        "SELECT CAST(NULL AS TEXT) AS controller_id, arm_id AS role, arm_id, arm_id AS name,
                workspace_id FROM arm_assignments"
    };
    let bindings = database
        .query_all(projection, params![], |row| {
            Ok((
                (row.get::<Option<String>>(0)?, row.get::<String>(1)?),
                Assignment {
                    id: row.get(2)?,
                    name: row.get(3)?,
                    workspace_id: row.get(4)?,
                },
            ))
        })?
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let mut assignments = Vec::new();
    for controller in controllers {
        for role in &controller.control_group_ids {
            let key = (external.then(|| controller.id.clone()), role.clone());
            let assignment = match bindings.get(&key) {
                Some(binding) => binding.clone(),
                None if external => continue,
                None => Assignment {
                    id: role.clone(),
                    name: role.clone(),
                    workspace_id: DEFAULT_WORKSPACE.to_string(),
                },
            };
            assignments.push(CatalogControlGroup {
                id: assignment.id,
                name: assignment.name,
                workspace_id: assignment.workspace_id,
                controller_id: controller.id.clone(),
                server_control_group: role.clone(),
            });
        }
    }
    Ok(assignments)
}

pub(super) fn read_identities(
    database: &Connection,
    actor: &Actor,
    controllers: &[ControllerDescriptor],
    view: &CatalogView,
) -> Result<Vec<RobotIdentity>> {
    let external = database.external_inventory();
    let projection = if external {
        "SELECT id, controller_id, workspace_id, location_name FROM catalog_robots"
    } else {
        "SELECT r.id, r.controller_id, e.workspace_id, e.name FROM workspace_robots r
         LEFT JOIN robot_enrollments e ON r.controller_id = e.controller_id"
    };
    let robots = database.query_all(projection, params![], |row| {
        Ok((
            row.get::<String>(0)?,
            row.get::<String>(1)?,
            row.get::<Option<String>>(2)?,
            row.get::<Option<String>>(3)?,
        ))
    })?;
    if robots.is_empty() {
        return Ok(Vec::new());
    }
    let (issuer, subject) = actor.principal().unwrap_or_default();
    let mut aliases: BTreeMap<(String, String), String> = database.query_all(
        "SELECT workspace_id, robot_id, alias FROM robot_aliases WHERE issuer = $1 AND subject = $2",
        params![issuer, subject],
        |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)),
    )?.into_iter().collect();
    let mut identities = Vec::new();
    for (id, controller_id, label_workspace, location_name) in robots {
        // INVARIANT: An enrollment records the original workspace. A move must
        // neither grant that team access nor disclose its location label.
        let workspace = if external {
            label_workspace.as_deref()
        } else {
            controllers
                .iter()
                .find(|controller| controller.id == controller_id)
                .and_then(|controller| view.controller_workspace(controller))
        };
        let Some(workspace) = workspace else { continue };
        identities.push(RobotIdentity {
            alias: aliases.remove(&(workspace.to_owned(), id.clone())),
            location_name: location_name.filter(|_| label_workspace.as_deref() == Some(workspace)),
            workspace_id: workspace.to_owned(),
            controller_id,
            id,
        });
    }
    Ok(identities)
}
