mod robots;

use crate::database::{Connection, params};
use crate::workspace_catalog::{RobotAccess, RobotLookup, WorkspaceCatalog};
use anyhow::{Context, Result};
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    AssignWorkspaceControlGroupRequest, AssignWorkspaceControlGroupResponse, ControllerDescriptor,
    CreateWorkspaceResponse, WorkspaceRole,
};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use super::{
    Actor, CatalogControlGroup, CatalogView, MembershipChange, UpdateWorkspaceMemberRequest,
    WorkspaceDatabase, account_memberships, participant_error, read_assignments, use_database,
    visible_workspaces,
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
    pub(super) fn builtin_database(&self) -> Option<WorkspaceDatabase> {
        match &self.0 {
            Backend::BuiltIn(database) => Some(database.clone()),
            Backend::External(_) => None,
        }
    }

    pub(super) fn built_in(database: WorkspaceDatabase) -> Self {
        Self(Backend::BuiltIn(database))
    }

    // WHY: A local catalog gave each controller a robot ID before robots were
    // recorded. The first record adopts it, so aliases and bookmarks survive.
    pub(super) fn existing_robot_id(&self, controller: &str) -> Result<Option<String>> {
        let Backend::BuiltIn(database) = &self.0 else {
            return Ok(None);
        };
        database.read(|connection| {
            connection.query_optional(
                "SELECT id FROM workspace_robots WHERE controller_id = $1",
                params![controller],
                |row| row.get(0),
            )
        })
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
        tokio::task::spawn_blocking(move || {
            // WHY: Routine authorization checks should not acquire the fleet write lock.
            let current = database.read(|connection| {
                if robots::identities_changed(connection, &controllers)? {
                    return Ok(None);
                }
                local_view(connection, &actor, &controllers).map(Some)
            })?;
            if let Some(view) = current {
                return Ok(view);
            }
            database.write(|connection| {
                robots::ensure_identities(connection, &controllers)?;
                local_view(connection, &actor, &controllers)
            })
        })
        .await?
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
        use_database(database, move |connection| {
            if !actor.is_operator()
                && !matches!(
                    account_memberships(connection, &actor)?.get(&workspace),
                    Some(WorkspaceRole::Admin)
                )
            {
                return Ok(participant_error(
                    StatusCode::FORBIDDEN,
                    "Workspace administrator permission required",
                ));
            }
            match input.role {
                MembershipChange::Admin | MembershipChange::Member => {
                    let role = if matches!(input.role, MembershipChange::Admin) {
                        "admin"
                    } else {
                        "member"
                    };
                    let changed = connection.execute(
                        "INSERT INTO workspace_memberships (workspace_id, issuer, subject, role)
                         SELECT id, $1, $2, $3 FROM workspaces WHERE id = $4
                         ON CONFLICT (workspace_id, issuer, subject) DO UPDATE SET role = excluded.role",
                        params![issuer, input.subject, role, workspace],
                    )?;
                    if changed == 0 {
                        return Ok(participant_error(StatusCode::NOT_FOUND, "Workspace unavailable"));
                    }
                }
                MembershipChange::Remove => {
                    connection.execute(
                        "DELETE FROM robot_aliases WHERE workspace_id = $1 AND issuer = $2 AND subject = $3",
                        params![workspace, issuer, input.subject],
                    )?;
                    connection.execute(
                        "DELETE FROM workspace_memberships WHERE workspace_id = $1 AND issuer = $2 AND subject = $3",
                        params![workspace, issuer, input.subject],
                    )?;
                }
            }
            if !matches!(input.role, MembershipChange::Admin) {
                // INVARIANT: Removing enrollment authority also revokes codes
                // that the previous administrator has already received.
                connection.execute(
                    "DELETE FROM rua_enrollment_codes WHERE controller_id IN (
                         SELECT controller_id FROM robot_enrollments
                         WHERE workspace_id = $1 AND issuer = $2 AND subject = $3
                     )",
                    params![workspace, issuer, input.subject],
                )?;
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await
    }

    pub(super) async fn create_workspace(&self, actor: Actor, name: String) -> Response {
        let database = match &self.0 {
            Backend::BuiltIn(database) => database.clone(),
            Backend::External(catalog) => return catalog.create_workspace_as(&actor, &name).await,
        };
        use_database(database, move |database| {
            let workspace = Uuid::new_v4();
            database.execute(
                "INSERT INTO workspaces (id, name) VALUES ($1, $2)",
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
                .query_optional(
                    "SELECT id FROM workspaces WHERE id = $1",
                    params![workspace_id],
                    |row| row.get::<String>(0),
                )?
                .is_none()
            {
                return Ok(participant_error(
                    StatusCode::NOT_FOUND,
                    "Workspace unavailable",
                ));
            }
            // INVARIANT: Moving a controller away and back must never restore
            // an old pairing code. An idempotent assignment keeps it valid.
            database.execute(
                "DELETE FROM rua_enrollment_codes WHERE controller_id = $1
                 AND NOT EXISTS (
                     SELECT 1 FROM arm_assignments WHERE arm_id = $1 AND workspace_id = $2
                 )",
                params![input.control_group_id, workspace_id],
            )?;
            database.execute(
                "INSERT INTO arm_assignments (arm_id, workspace_id) VALUES ($1, $2)
                 ON CONFLICT (arm_id) DO UPDATE SET workspace_id = excluded.workspace_id",
                params![input.control_group_id, workspace_id],
            )?;
            Ok(Json(AssignWorkspaceControlGroupResponse { assigned: true }).into_response())
        })
        .await
    }
}

fn local_view(
    database: &Connection,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller_pairing::{PairingSource, pending_enrollment_code, seed_enrollment};

    #[tokio::test]
    async fn a_workspace_transfer_permanently_invalidates_the_pending_code() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = WorkspaceDatabase::sqlite(&directory.path().join("test.sqlite3"))?;
        let catalog = Catalog::built_in(database.clone());
        let request = Uuid::new_v4();
        let controller = "bench";
        seed_enrollment(&database, controller, request)?;
        let pending =
            || database.read(|connection| pending_enrollment_code(connection, controller, request));
        let code = pending()?.context("Missing enrollment")?;
        let source = PairingSource::for_controller(None, Some(&database), controller)?
            .context("No active pairing source")?;
        let controllers = [ControllerDescriptor {
            id: controller.to_owned(),
            control_group_ids: vec![controller.to_owned()],
            robot_id: None,
        }];
        let assign = |workspace| {
            catalog.assign_control_group(
                Actor::Local,
                workspace,
                AssignWorkspaceControlGroupRequest {
                    control_group_id: controller.to_owned(),
                },
                &controllers,
            )
        };
        let original = super::super::DEFAULT_WORKSPACE;
        assert_eq!(assign(original).await.status(), StatusCode::OK);
        assert!(pending()?.is_some_and(|current| current == code));
        let response = catalog
            .create_workspace(Actor::Local, "Lab".to_owned())
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: CreateWorkspaceResponse =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(
            assign(created.workspace_id.parse()?).await.status(),
            StatusCode::OK
        );
        assert_eq!(assign(original).await.status(), StatusCode::OK);
        assert!(!source.redeem(code)?);
        Ok(())
    }
}
