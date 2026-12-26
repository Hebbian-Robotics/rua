mod robots;

use crate::workspace_catalog::{RobotAccess, RobotLookup, WorkspaceCatalog};
use anyhow::{Context, Result};
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    AssignWorkspaceControlGroupRequest, AssignWorkspaceControlGroupResponse, ControllerDescriptor,
    CreateWorkspaceResponse, WorkspaceRole,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use super::{
    Actor, CatalogControlGroup, CatalogView, MembershipChange, UpdateWorkspaceMemberRequest,
    WorkspaceDatabase, account_memberships, participant_error, read_assignments,
    run_database_operation, use_database, visible_workspaces,
};

const ROBOT_ACCESS_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(in crate::run::groups) struct Catalog(Backend);

#[derive(Clone)]
enum Backend {
    BuiltIn(WorkspaceDatabase),
    External(Arc<dyn WorkspaceCatalog>),
}

impl Catalog {
    pub(super) fn built_in(database: WorkspaceDatabase) -> Self {
        Self(Backend::BuiltIn(database))
    }

    // WHY: A local catalog gave each controller a robot ID before robots were
    // recorded. The first record adopts it, so aliases and bookmarks survive.
    pub(super) fn existing_robot_id(&self, controller: &str) -> Result<Option<String>> {
        let Backend::BuiltIn(database) = &self.0 else {
            return Ok(None);
        };
        let Some(path) = database.path.as_deref().filter(|path| path.exists()) else {
            return Ok(None);
        };
        let connection = super::open_database(path)?;
        let has_table = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'workspace_robots')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        if !has_table {
            return Ok(None);
        }
        Ok(connection
            .query_row(
                "SELECT id FROM workspace_robots WHERE controller_id = ?1",
                [controller],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(in crate::run::groups) fn external(catalog: Arc<dyn WorkspaceCatalog>) -> Self {
        Self(Backend::External(catalog))
    }

    pub(in crate::run::groups) async fn robot_access(
        &self,
        workspace: &str,
    ) -> Result<RobotAccess> {
        match &self.0 {
            // WHY: A catalog that never answers would hold up every later connection
            // and stop the checks on an open session.
            Backend::External(catalog) => {
                tokio::time::timeout(ROBOT_ACCESS_DEADLINE, catalog.robot_access(workspace))
                    .await
                    .context("The workspace catalog took too long to answer")?
            }
            Backend::BuiltIn(_) => Ok(RobotAccess::Allowed),
        }
    }

    pub(super) fn can_create(&self, actor: &Actor) -> bool {
        match &self.0 {
            Backend::External(catalog) => catalog.can_create(actor),
            Backend::BuiltIn(_) => actor.is_operator(),
        }
    }

    pub(super) async fn robot_route(
        &self,
        actor: &Actor,
        controllers: &[ControllerDescriptor],
        robot: Uuid,
    ) -> Result<RobotLookup> {
        match &self.0 {
            Backend::External(catalog) => catalog.robot_route(actor, controllers, robot).await,
            Backend::BuiltIn(_) => Ok(self
                .view(actor.clone(), controllers)
                .await?
                .into_robot_route(robot)),
        }
    }

    pub(super) async fn view(
        &self,
        actor: Actor,
        controllers: &[ControllerDescriptor],
    ) -> Result<CatalogView> {
        let database = match &self.0 {
            Backend::External(catalog) => return catalog.view(&actor, controllers).await,
            Backend::BuiltIn(database) => database.clone(),
        };
        let controllers = controllers.to_vec();
        run_database_operation(database, move |database| {
            robots::ensure_identities(database, &controllers)?;
            let transaction = Transaction::new_unchecked(database, TransactionBehavior::Deferred)?;
            let view = local_view(&transaction, &actor, &controllers)?;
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
            Backend::External(catalog) => {
                return catalog.change_member_as(&actor, workspace, input).await;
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
            Backend::External(catalog) => return catalog.create_workspace_as(&actor, &name).await,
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

    pub(super) async fn assign_control_group(
        &self,
        actor: Actor,
        workspace: Uuid,
        input: AssignWorkspaceControlGroupRequest,
        controllers: &[ControllerDescriptor],
    ) -> Response {
        let database = match &self.0 {
            Backend::BuiltIn(database) if actor.is_operator() => database.clone(),
            // INVARIANT: External hardware allocation is authorized by the catalog's
            // organizer grant in the same transaction as the assignment.
            Backend::External(catalog) if matches!(actor, Actor::Account { .. }) => {
                return catalog
                    .assign_control_group_as(&actor, workspace, input)
                    .await;
            }
            Backend::BuiltIn(_) | Backend::External(_) => {
                return participant_error(
                    StatusCode::FORBIDDEN,
                    "An instance operator or signed-in inventory organizer must assign the control group",
                );
            }
        };
        if !controllers.iter().any(|controller| {
            controller
                .control_group_ids
                .contains(&input.control_group_id)
        }) {
            return participant_error(StatusCode::NOT_FOUND, "Control group unavailable");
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
                params![input.control_group_id, workspace_id],
            )?;
            Ok(Json(AssignWorkspaceControlGroupResponse { assigned: true }).into_response())
        })
        .await
    }
}

fn local_view(
    database: &rusqlite::Connection,
    actor: &Actor,
    controllers: &[ControllerDescriptor],
) -> Result<CatalogView> {
    let workspaces = visible_workspaces(database, actor)?;
    let control_groups: Vec<CatalogControlGroup> = read_assignments(database, controllers)?
        .into_iter()
        .filter(|control_group| {
            workspaces
                .iter()
                .any(|membership| membership.workspace.id == control_group.workspace_id)
        })
        .collect();
    let mut view = CatalogView {
        workspaces,
        control_groups,
        robots: Vec::new(),
    };
    view.robots = robots::read_identities(database, actor, controllers, &view)?;
    Ok(view)
}
