mod postgres;
mod robots;

use std::ffi::OsString;

use anyhow::Result;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    AssignWorkspaceArmRequest, AssignWorkspaceArmResponse, ControllerDescriptor,
    CreateWorkspaceResponse, WorkspaceRole,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use tokio::runtime::Handle;
use uuid::Uuid;

use super::{
    Actor, CatalogArm, CatalogView, MembershipChange, UpdateWorkspaceMemberRequest,
    WorkspaceDatabase, account_memberships, participant_error, read_assignments,
    run_database_operation, use_database, visible_workspaces,
};

#[derive(Clone)]
pub(super) struct Catalog(Backend);

#[derive(Clone)]
enum Backend {
    BuiltIn(WorkspaceDatabase),
    Hosted(postgres::PostgresCatalog),
}

impl Catalog {
    pub(super) fn built_in(database: WorkspaceDatabase) -> Self {
        Self(Backend::BuiltIn(database))
    }

    pub(super) fn hosted(runtime: &Handle, url: OsString) -> Result<Self> {
        Ok(Self(Backend::Hosted(postgres::PostgresCatalog::connect(
            runtime, url,
        )?)))
    }

    pub(super) async fn verify_arm_key(&self, token: &str, issuer: &str) -> Result<Option<Actor>> {
        match &self.0 {
            Backend::Hosted(postgres) => postgres.verify_arm_key(token, issuer).await,
            Backend::BuiltIn(_) => Ok(None),
        }
    }

    pub(super) fn can_create(&self, actor: &Actor) -> bool {
        match &self.0 {
            Backend::Hosted(_) => matches!(actor, Actor::Account { .. }),
            Backend::BuiltIn(_) => actor.is_operator(),
        }
    }

    pub(super) async fn view(
        &self,
        actor: Actor,
        controllers: &[ControllerDescriptor],
        robot_workspace: Option<Uuid>,
    ) -> Result<CatalogView> {
        let database = match &self.0 {
            Backend::Hosted(postgres) => return postgres.view(&actor, controllers).await,
            Backend::BuiltIn(database) => database.clone(),
        };
        let controllers = controllers.to_vec();
        run_database_operation(database, move |database| {
            let workspace = robot_workspace.map(|id| id.to_string());
            let behavior = if workspace.is_some() {
                TransactionBehavior::Immediate
            } else {
                TransactionBehavior::Deferred
            };
            let transaction = Transaction::new_unchecked(database, behavior)?;
            let view = local_view(&transaction, &actor, &controllers, workspace.as_deref())?;
            transaction.commit()?;
            Ok(view)
        })
        .await
    }

    pub(super) async fn change_member(
        &self,
        actor: Actor,
        issuer: String,
        workspace: Uuid,
        input: UpdateWorkspaceMemberRequest,
    ) -> Response {
        let database = match &self.0 {
            Backend::BuiltIn(database) => database.clone(),
            Backend::Hosted(postgres) => {
                return postgres.change_member_as(&actor, workspace, input).await;
            }
        };
        let workspace = workspace.to_string();
        use_database(database, move |database| {
        let transaction = Transaction::new_unchecked(database, TransactionBehavior::Immediate)?;
        if !actor.is_operator() && !matches!(account_memberships(&transaction, &actor)?.get(&workspace), Some(WorkspaceRole::Admin)) {
            return Ok(participant_error(StatusCode::FORBIDDEN, "Workspace administrator permission required"));
        }
        match input.role {
            MembershipChange::Admin | MembershipChange::Member => {
                let role = if matches!(input.role, MembershipChange::Admin) { "admin" } else { "member" };
                let changed = transaction.execute(
                    "INSERT INTO workspace_memberships (workspace_id, issuer, subject, role)
                     SELECT id, ?2, ?3, ?4 FROM workspaces WHERE id = ?1
                     ON CONFLICT (workspace_id, issuer, subject) DO UPDATE SET role = excluded.role",
                    params![workspace, issuer, input.subject, role],
                )?;
                if changed == 0 {
                    return Ok(participant_error(StatusCode::NOT_FOUND, "Workspace unavailable"));
                }
            }
            MembershipChange::Remove => {
                transaction.execute(
                    "DELETE FROM robot_aliases WHERE workspace_id = ?1 AND issuer = ?2 AND subject = ?3",
                    params![workspace, issuer, input.subject],
                )?;
                transaction.execute(
                    "DELETE FROM workspace_memberships WHERE workspace_id = ?1 AND issuer = ?2 AND subject = ?3",
                    params![workspace, issuer, input.subject],
                )?;
            }
        }
        transaction.commit()?;
        Ok(StatusCode::NO_CONTENT.into_response())
    }).await
    }

    pub(super) async fn create_workspace(&self, actor: Actor, name: String) -> Response {
        let database = match &self.0 {
            Backend::BuiltIn(database) => database.clone(),
            Backend::Hosted(postgres) => return postgres.create_workspace_as(&actor, &name).await,
        };
        use_database(database, move |database| {
            let workspace = Uuid::new_v4();
            database.execute(
                "INSERT INTO workspaces (id, name) VALUES (?1, ?2)",
                params![workspace.to_string(), name],
            )?;
            Ok((
                StatusCode::CREATED,
                Json(CreateWorkspaceResponse {
                    workspace_id: workspace.to_string(),
                }),
            )
                .into_response())
        })
        .await
    }

    pub(super) async fn assign_arm(
        &self,
        actor: Actor,
        workspace: Uuid,
        input: AssignWorkspaceArmRequest,
        controllers: &[ControllerDescriptor],
    ) -> Response {
        let database = match &self.0 {
            Backend::BuiltIn(database) if actor.is_operator() => database.clone(),
            // INVARIANT: Hosted hardware allocation is authorized by the catalog's
            // organizer grant in the same transaction as the assignment.
            Backend::Hosted(postgres) if matches!(actor, Actor::Account { .. }) => {
                return postgres.assign_arm_as(&actor, workspace, input).await;
            }
            _ => {
                return participant_error(
                    StatusCode::FORBIDDEN,
                    "An instance operator or signed-in inventory organizer must assign the arm",
                );
            }
        };
        if !controllers
            .iter()
            .any(|controller| controller.arm_ids.contains(&input.arm_id))
        {
            return participant_error(StatusCode::NOT_FOUND, "Arm unavailable");
        }
        use_database(database, move |database| {
            let workspace_id = workspace.to_string();
            if database
                .query_row(
                    "SELECT id FROM workspaces WHERE id = ?1",
                    [&workspace_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .is_none()
            {
                return Ok(participant_error(
                    StatusCode::NOT_FOUND,
                    "Workspace unavailable",
                ));
            }
            database.execute(
                "INSERT INTO arm_assignments (arm_id, workspace_id) VALUES (?1, ?2)
             ON CONFLICT (arm_id) DO UPDATE SET workspace_id = excluded.workspace_id",
                params![input.arm_id, workspace_id],
            )?;
            Ok(Json(AssignWorkspaceArmResponse { assigned: true }).into_response())
        })
        .await
    }
}

fn local_view(
    database: &rusqlite::Connection,
    actor: &Actor,
    controllers: &[ControllerDescriptor],
    robot_workspace: Option<&str>,
) -> Result<CatalogView> {
    let workspaces = visible_workspaces(database, actor)?;
    let arms = read_assignments(database, controllers)?
        .into_iter()
        .filter(|arm| {
            workspaces
                .iter()
                .any(|membership| membership.workspace.id == arm.workspace_id)
        })
        .map(|assignment| CatalogArm {
            server_arm: assignment.id.clone(),
            assignment,
        })
        .collect();
    let mut view = CatalogView {
        workspaces,
        arms,
        robots: Vec::new(),
    };
    if let Some(workspace) = robot_workspace {
        view.robots = robots::read_identities(database, actor, controllers, &view, workspace)?;
    }
    Ok(view)
}
