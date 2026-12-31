mod enrollment;
mod robots;

use crate::database::{Connection, params};
use crate::workspace_catalog::{AccountTokenStore, ViewerGrantJournal, WorkspaceCatalog};
use anyhow::Result;
use hebbian_contracts::{AssignWorkspaceControlGroupRequest, ControllerDescriptor, WorkspaceRole};
use std::sync::Arc;
use uuid::Uuid;

use super::{
    Actor, CatalogView, CatalogWrite, CatalogWriteError, MembershipChange,
    UpdateWorkspaceMemberRequest, WorkspaceDatabase, account_memberships, read_assignments,
    visible_workspaces, write_catalog,
};

#[async_trait::async_trait]
impl WorkspaceCatalog for WorkspaceDatabase {
    fn account_tokens(&self) -> Arc<dyn AccountTokenStore> {
        Arc::new(super::tokens::BuiltInAccountTokens(self.clone()))
    }

    fn viewer_grants(&self) -> Result<Arc<dyn ViewerGrantJournal>> {
        Ok(Arc::new(crate::web::LocalViewerGrants::from_database(
            self.clone(),
        )?))
    }

    fn can_create(&self, actor: &Actor) -> bool {
        actor.is_operator()
    }

    async fn view(
        &self,
        actor: &Actor,
        controllers: &[ControllerDescriptor],
    ) -> Result<CatalogView> {
        let database = self.clone();
        let actor = actor.clone();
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

    async fn change_member_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: UpdateWorkspaceMemberRequest,
    ) -> CatalogWrite {
        let actor = actor.clone();
        let workspace = workspace.to_string();
        write_catalog(self.clone(), move |connection| {
            let Actor::Account { issuer, .. } = &actor else {
                return Ok(Err(CatalogWriteError::Forbidden("Sign in to manage workspace members")));
            };
            if !actor.is_operator()
                && !matches!(
                    account_memberships(connection, &actor)?.get(&workspace),
                    Some(WorkspaceRole::Admin)
                )
            {
                return Ok(Err(CatalogWriteError::Forbidden(
                    "Workspace administrator permission required",
                )));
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
                        return Ok(Err(CatalogWriteError::NotFound("Workspace unavailable")));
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
            Ok(Ok(()))
        })
        .await
    }

    async fn create_workspace_as(&self, _actor: &Actor, name: &str) -> CatalogWrite<Uuid> {
        let name = name.to_owned();
        write_catalog(self.clone(), move |database| {
            let workspace = Uuid::new_v4();
            database.execute(
                "INSERT INTO workspaces (id, name) VALUES ($1, $2)",
                params![workspace.to_string(), name],
            )?;
            Ok(Ok(workspace))
        })
        .await
    }

    async fn assign_control_group_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: AssignWorkspaceControlGroupRequest,
        controllers: &[ControllerDescriptor],
    ) -> CatalogWrite {
        if !actor.is_operator() {
            return Err(super::assignment_forbidden());
        }
        if !controllers.iter().any(|controller| {
            controller
                .control_group_ids
                .contains(&input.control_group_id)
        }) {
            return Err(CatalogWriteError::NotFound("Control group unavailable"));
        }
        write_catalog(self.clone(), move |database| {
            let workspace_id = workspace.to_string();
            if database
                .query_optional(
                    "SELECT id FROM workspaces WHERE id = $1",
                    params![workspace_id],
                    |row| row.get::<String>(0),
                )?
                .is_none()
            {
                return Ok(Err(CatalogWriteError::NotFound("Workspace unavailable")));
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
            Ok(Ok(()))
        })
        .await
    }

    async fn set_alias(
        &self,
        actor: &Actor,
        workspace: Uuid,
        robot_id: Uuid,
        alias: &str,
        controllers: &[ControllerDescriptor],
    ) -> CatalogWrite {
        let actor = actor.clone();
        let controllers = controllers.to_vec();
        let alias = alias.to_owned();
        write_catalog(self.clone(), move |database| {
            let workspace = workspace.to_string();
            let robot_id = robot_id.to_string();
            let view = local_view(database, &actor, &controllers)?;
            if !view
                .robots
                .iter()
                .any(|robot| robot.id == robot_id && robot.workspace_id == workspace)
            {
                return Ok(Err(CatalogWriteError::NotFound("Robot unavailable")));
            }
            let (issuer, subject) = actor.principal().unwrap_or_default();
            let conflict: bool = database.query_row(
                "SELECT EXISTS(SELECT 1 FROM robot_aliases WHERE workspace_id = $1 AND issuer = $2
                 AND subject = $3 AND alias = $4 AND robot_id <> $5)",
                params![workspace, issuer, subject, alias, robot_id],
                |row| row.get(0),
            )?;
            if conflict {
                return Ok(Err(CatalogWriteError::Conflict("Choose a different robot alias")));
            }
            database.execute(
                "INSERT INTO robot_aliases (workspace_id, robot_id, issuer, subject, alias)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (workspace_id, robot_id, issuer, subject) DO UPDATE SET alias = excluded.alias",
                params![workspace, robot_id, issuer, subject, alias],
            )?;
            Ok(Ok(()))
        })
        .await
    }
}

fn local_view(
    database: &Connection,
    actor: &Actor,
    controllers: &[ControllerDescriptor],
) -> Result<CatalogView> {
    let mut view = CatalogView::new(
        visible_workspaces(database, actor)?,
        read_assignments(database, controllers)?,
        Vec::new(),
    );
    view.robots = robots::read_identities(database, actor, controllers, &view)?;
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller_pairing::{pending_enrollment_code, seed_enrollment};
    use crate::enrollment::EnrollmentDatabase;
    use anyhow::Context;

    #[test]
    fn stale_inventory_cannot_route_a_robot_after_membership_removal() {
        use crate::workspace_catalog::{CatalogControlGroup, RobotIdentity, RobotLookup};
        let robot = Uuid::new_v4();
        let view = CatalogView::new(
            Vec::new(),
            vec![CatalogControlGroup {
                id: "arm".into(),
                name: "Arm".into(),
                workspace_id: "lab".into(),
                controller_id: "bench".into(),
                server_control_group: "left".into(),
            }],
            vec![RobotIdentity {
                id: robot.to_string(),
                workspace_id: "lab".into(),
                controller_id: "offline".into(),
                location_name: None,
                alias: None,
            }],
        );
        assert!(view.control_groups.is_empty());
        assert!(matches!(
            view.into_robot_route(robot),
            RobotLookup::Missing(_)
        ));
    }

    #[tokio::test]
    async fn a_workspace_transfer_permanently_invalidates_the_pending_code() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = WorkspaceDatabase::sqlite(&directory.path().join("test.sqlite3"))?;
        let request = Uuid::new_v4();
        let controller = "bench";
        seed_enrollment(&database, controller, request)?;
        let pending =
            || database.read(|connection| pending_enrollment_code(connection, controller, request));
        let code = pending()?.context("Missing enrollment")?;
        let controllers = [ControllerDescriptor {
            id: controller.to_owned(),
            control_group_ids: vec![controller.to_owned()],
            robot_id: None,
        }];
        let assign = |workspace| {
            database.assign_control_group_as(
                &Actor::Local,
                workspace,
                AssignWorkspaceControlGroupRequest {
                    control_group_id: controller.to_owned(),
                },
                &controllers,
            )
        };
        let original = super::super::DEFAULT_WORKSPACE;
        assign(original).await.unwrap();
        assert!(pending()?.is_some_and(|current| current == code));
        let created = database
            .create_workspace_as(&Actor::Local, "Lab")
            .await
            .unwrap();
        assign(created).await.unwrap();
        assign(original).await.unwrap();
        assert!(!EnrollmentDatabase::from(database.clone()).redeem_pairing(
            controller,
            code,
            "https://bench.example",
            None
        )?);
        Ok(())
    }
}
