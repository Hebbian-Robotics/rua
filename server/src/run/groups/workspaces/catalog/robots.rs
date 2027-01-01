use crate::database::{Connection, params};
use crate::workspace_catalog::{Principal, WorkspaceAuthority};
use anyhow::{Context, Result};
use hebbian_contracts::ControllerDescriptor;
use std::collections::BTreeMap;
use uuid::Uuid;

use super::super::{Actor, CatalogControlGroup, CatalogView, DEFAULT_WORKSPACE, RobotIdentity};

impl Connection<'_> {
    fn discovery_authority(&self) -> Result<&WorkspaceAuthority> {
        self.workspace_authority()
            .context("Robot discovery requires a workspace catalog")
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
    // INVARIANT: An inventory authority publishes its own current robot IDs.
    // Missing rows can mean revocation, so never replace them on discovery.
    if matches!(
        database.discovery_authority()?,
        WorkspaceAuthority::Catalog(_)
    ) || controllers.is_empty()
    {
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

pub(super) fn read_assignments(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<Vec<CatalogControlGroup>> {
    if controllers.is_empty() {
        return Ok(Vec::new());
    }
    if let WorkspaceAuthority::Catalog(inventory) = database.discovery_authority()? {
        // INVARIANT: Only explicit bindings to a currently served role can
        // expose a control group from the inventory.
        let bindings = database
            .with_postgres(async |transaction| inventory.control_groups(transaction).await)?;
        let mut by_role = bindings
            .into_iter()
            .map(|binding| {
                (
                    (
                        binding.controller_id.clone(),
                        binding.server_control_group.clone(),
                    ),
                    binding,
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut assignments = Vec::new();
        for controller in controllers {
            for role in &controller.control_group_ids {
                if let Some(binding) = by_role.remove(&(controller.id.clone(), role.clone())) {
                    assignments.push(binding);
                }
            }
        }
        return Ok(assignments);
    }
    let workspaces = database
        .query_all(
            "SELECT arm_id, workspace_id FROM arm_assignments",
            params![],
            |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
        )?
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let mut assignments = Vec::new();
    for controller in controllers {
        for role in &controller.control_group_ids {
            assignments.push(CatalogControlGroup {
                id: role.clone(),
                name: role.clone(),
                workspace_id: workspaces
                    .get(role)
                    .cloned()
                    .unwrap_or_else(|| DEFAULT_WORKSPACE.to_string()),
                controller_id: controller.id.clone(),
                server_control_group: role.clone(),
            });
        }
    }
    Ok(assignments)
}

fn controller_identities(
    database: &Connection,
    controllers: &[ControllerDescriptor],
    view: &CatalogView,
) -> Result<Vec<RobotIdentity>> {
    let rows = database.query_all(
        "SELECT r.id, r.controller_id, e.workspace_id, e.name FROM workspace_robots r
         LEFT JOIN robot_enrollments e ON r.controller_id = e.controller_id",
        params![],
        |row| {
            Ok((
                row.get::<String>(0)?,
                row.get::<String>(1)?,
                row.get::<Option<String>>(2)?,
                row.get::<Option<String>>(3)?,
            ))
        },
    )?;
    let mut identities = Vec::new();
    for (id, controller_id, label_workspace, location_name) in rows {
        // INVARIANT: An enrollment records the original workspace. A move must
        // neither grant that team access nor disclose its location label.
        let Some(workspace) = controllers
            .iter()
            .find(|controller| controller.id == controller_id)
            .and_then(|controller| view.controller_workspace(controller))
        else {
            continue;
        };
        identities.push(RobotIdentity {
            alias: None,
            location_name: location_name.filter(|_| label_workspace.as_deref() == Some(workspace)),
            workspace_id: workspace.to_owned(),
            controller_id,
            id,
        });
    }
    Ok(identities)
}

pub(super) fn read_identities(
    database: &Connection,
    actor: &Actor,
    controllers: &[ControllerDescriptor],
    view: &CatalogView,
) -> Result<Vec<RobotIdentity>> {
    let mut robots = match database.discovery_authority()? {
        WorkspaceAuthority::Catalog(inventory) => {
            database.with_postgres(async |transaction| inventory.robots(transaction).await)?
        }
        WorkspaceAuthority::InstanceOperators => {
            controller_identities(database, controllers, view)?
        }
    };
    if robots.is_empty() {
        return Ok(robots);
    }
    let Principal { issuer, subject } = actor.alias_owner();
    let aliases = database.query_all(
        "SELECT workspace_id, robot_id, alias FROM robot_aliases WHERE issuer = $1 AND subject = $2",
        params![issuer, subject],
        |row| Ok(((row.get::<String>(0)?, row.get::<String>(1)?), row.get::<String>(2)?)),
    )?.into_iter().collect::<BTreeMap<_, _>>();
    for robot in &mut robots {
        robot.alias = aliases
            .get(&(robot.workspace_id.clone(), robot.id.clone()))
            .cloned();
    }
    Ok(robots)
}
