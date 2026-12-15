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
        } => (issuer, subject),
        Actor::Local => ("", ""),
    }
}

/// Give every installed controller a robot ID once. The ID survives workspace
/// moves and alias changes.
pub(super) fn ensure_identities(
    database: &Connection,
    controllers: &[ControllerDescriptor],
) -> Result<()> {
    let mut missing = Vec::new();
    for controller in controllers {
        let known = database
            .query_row(
                "SELECT 1 FROM workspace_robots WHERE controller_id = ?1",
                [&controller.id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !known {
            missing.push(&controller.id);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let transaction = Transaction::new_unchecked(database, TransactionBehavior::Immediate)?;
    for controller_id in missing {
        transaction.execute(
            "INSERT OR IGNORE INTO workspace_robots (id, controller_id) VALUES (?1, ?2)",
            params![Uuid::new_v4().to_string(), controller_id],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// The robots in the actor's visible workspaces, with the actor's own aliases.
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
