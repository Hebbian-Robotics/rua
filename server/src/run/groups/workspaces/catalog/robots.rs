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

pub(super) fn read_identities(
    database: &Connection,
    actor: &Actor,
    controllers: &[ControllerDescriptor],
    view: &CatalogView,
    workspace: &str,
) -> Result<Vec<RobotIdentity>> {
    let (issuer, subject) = principal(actor);
    let mut identities = Vec::new();
    for controller in controllers {
        if view.controller_workspace(controller) != Some(workspace) {
            continue;
        }
        // INVARIANT: Persist identity independently of a workspace move or alias change.
        let existing = database
            .query_row(
                "SELECT id FROM workspace_robots WHERE controller_id = ?1",
                [&controller.id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let id = if let Some(id) = existing {
            id
        } else {
            let id = Uuid::new_v4().to_string();
            database.execute(
                "INSERT INTO workspace_robots (id, controller_id) VALUES (?1, ?2)",
                params![id, controller.id],
            )?;
            id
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
            Backend::Hosted(postgres) => {
                return postgres.set_alias(&actor, workspace, robot_id, alias).await;
            }
            Backend::BuiltIn(database) => database.clone(),
        };
        use_database(database, move |database| {
            let transaction = Transaction::new_unchecked(database, TransactionBehavior::Immediate)?;
            let workspace = workspace.to_string();
            let robot_id = robot_id.to_string();
            let view = super::local_view(&transaction, &actor, &controllers, Some(&workspace))?;
            if !view.robots.iter().any(|robot| robot.id == robot_id) {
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
