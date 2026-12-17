use anyhow::Result;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{ControllerDescriptor, RobotAlias};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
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

// INVARIANT: Every controller has one current robot ID. Without recorded robots
// the ID is minted once and survives workspace moves and alias changes. With
// recorded robots the controller reports its current robot; a different one
// retires the previous ID. Its aliases go with it, because an alias names one
// exact setup and never moves to a new robot on its own.
pub(super) fn ensure_identities(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<()> {
    let mut changes = Vec::new();
    for controller in controllers {
        let known = database
            .query_row(
                "SELECT id FROM workspace_robots WHERE controller_id = ?1",
                [&controller.id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        match (&known, &controller.robot_id) {
            (Some(known), Some(current)) if known == current => {}
            (Some(_), None) => {}
            _ => changes.push((controller, known)),
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    let transaction = Transaction::new_unchecked(database, TransactionBehavior::Immediate)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default();
    for (controller, previous) in changes {
        let current = controller
            .robot_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        if let Some(previous) = previous {
            transaction.execute(
                "INSERT OR IGNORE INTO retired_robots (id, controller_id, retired_unix_millis)
                 VALUES (?1, ?2, ?3)",
                params![previous, controller.id, now],
            )?;
            transaction.execute("DELETE FROM robot_aliases WHERE robot_id = ?1", [&previous])?;
            transaction.execute(
                "UPDATE workspace_robots SET id = ?1 WHERE controller_id = ?2",
                params![current, controller.id],
            )?;
        } else {
            transaction.execute(
                "INSERT OR IGNORE INTO workspace_robots (id, controller_id) VALUES (?1, ?2)",
                params![current, controller.id],
            )?;
        }
    }
    transaction.commit()?;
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
        let Some(id) = database
            .query_row(
                "SELECT id FROM workspace_robots WHERE controller_id = ?1",
                [&controller.id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            continue;
        };
        let alias = database
            .query_row(
                "SELECT alias FROM robot_aliases
             WHERE workspace_id = ?1 AND robot_id = ?2 AND issuer = ?3 AND subject = ?4",
                params![workspace, id, issuer, subject],
                |row| row.get(0),
            )
            .optional()?;
        identities.push(RobotIdentity {
            id,
            controller_id: controller.id.clone(),
            workspace_id: workspace.to_owned(),
            alias,
            location_name: None,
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
            let transaction = Transaction::new_unchecked(database, TransactionBehavior::Immediate)?;
            let workspace = workspace.to_string();
            let robot_id = robot_id.to_string();
            let view = super::local_view(&transaction, &actor, &controllers)?;
            if !view
                .robots
                .iter()
                .any(|robot| robot.id == robot_id && robot.workspace_id == workspace)
            {
                return Ok(participant_error(StatusCode::NOT_FOUND, "Robot unavailable"));
            }
            let (issuer, subject) = principal(&actor);
            let conflict: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM robot_aliases WHERE workspace_id = ?1 AND issuer = ?2
                 AND subject = ?3 AND alias = ?4 AND robot_id <> ?5)",
                params![workspace, issuer, subject, alias, robot_id], |row| row.get(0),
            )?;
            if conflict {
                return Ok(participant_error(StatusCode::CONFLICT, "Choose a different robot alias"));
            }
            transaction.execute(
                "INSERT INTO robot_aliases (workspace_id, robot_id, issuer, subject, alias)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (workspace_id, robot_id, issuer, subject) DO UPDATE SET alias = excluded.alias",
                params![workspace, robot_id, issuer, subject, alias],
            )?;
            transaction.commit()?;
            Ok(Json(RobotAlias { robot_id, alias }).into_response())
        }).await
    }
}
