mod enrollment;
mod robots;

use crate::database::{Connection, params};
use crate::workspace_catalog::{
    AccountTokenStore, RobotAccess, RobotLookup, ViewerGrantJournal, WorkspaceCatalog,
};
use anyhow::Result;
use hebbian_contracts::{
    AssignWorkspaceControlGroupRequest, ControllerDescriptor, WorkspaceMembership, WorkspaceRole,
    WorkspaceSummary,
};
use std::sync::Arc;
use uuid::Uuid;

use super::{
    Actor, CatalogView, CatalogWrite, CatalogWriteError, MembershipChange,
    UpdateWorkspaceMemberRequest, WorkspaceDatabase, run_database_operation,
};

// INVARIANT: Scope reads and writes in the same transaction as the
// authorization decision. A pooled connection never keeps a caller identity.
fn identify(connection: &Connection, actor: &Actor) -> Result<()> {
    if connection.external_inventory() {
        let (issuer, subject) = actor
            .principal()
            .ok_or_else(|| anyhow::anyhow!("Missing workspace principal"))?;
        connection.query_row(
            "SELECT set_config('rua.issuer', $1, true), set_config('rua.subject', $2, true)",
            params![issuer, subject],
            |_| Ok(()),
        )?;
    }
    Ok(())
}

async fn write_catalog<T: Send + 'static>(
    database: WorkspaceDatabase,
    actor: &Actor,
    operation: impl FnOnce(&Connection, &Actor) -> Result<CatalogWrite<T>> + Send + 'static,
) -> CatalogWrite<T> {
    let actor = actor.clone();
    run_database_operation(database, move |connection| {
        identify(connection, &actor)?;
        operation(connection, &actor)
    })
    .await
    .unwrap_or_else(|error| {
        let code = error
            .downcast_ref::<sqlx_core::Error>()
            .and_then(sqlx_core::Error::as_database_error)
            .and_then(sqlx_core::error::DatabaseError::code);
        Err(match code.as_deref() {
            Some("42501") => {
                CatalogWriteError::Forbidden("Your account cannot make this workspace change")
            }
            Some("22023" | "22P02") => CatalogWriteError::Invalid("Invalid workspace change"),
            Some("PT404") => CatalogWriteError::NotFound("Workspace, account, or arm unavailable"),
            Some("23505") => CatalogWriteError::Conflict("Workspace entry already exists"),
            Some("PT409") => CatalogWriteError::Conflict("Arm is unavailable for assignment"),
            _ => {
                tracing::error!(
                    code = code.as_deref(),
                    "Workspace database operation failed"
                );
                CatalogWriteError::Unavailable
            }
        })
    })
}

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
        if self.workspace_policy().is_some() {
            matches!(actor, Actor::Account { .. })
        } else {
            actor.is_operator()
        }
    }

    async fn robot_access(&self, workspace: &str) -> Result<RobotAccess> {
        match self.workspace_policy() {
            Some(policy) => policy.robot_access(workspace).await,
            None => Ok(RobotAccess::Allowed),
        }
    }

    async fn robot_route(
        &self,
        actor: &Actor,
        controllers: &[ControllerDescriptor],
        robot: Uuid,
    ) -> Result<RobotLookup> {
        if let Some(policy) = self.workspace_policy() {
            return policy.robot_route(actor, robot).await;
        }
        Ok(self.view(actor, controllers).await?.into_robot_route(robot))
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
                identify(connection, &actor)?;
                if robots::identities_changed(connection, &controllers)? {
                    return Ok(None);
                }
                catalog_view(connection, &actor, &controllers).map(Some)
            })?;
            if let Some(view) = current {
                return Ok(view);
            }
            database.write(|connection| {
                identify(connection, &actor)?;
                robots::ensure_identities(connection, &controllers)?;
                catalog_view(connection, &actor, &controllers)
            })
        })
        .await?
    }

    async fn change_member_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        mut input: UpdateWorkspaceMemberRequest,
    ) -> CatalogWrite {
        if let Some(policy) = self.workspace_policy() {
            input.subject = policy.member_subject(&input.subject)?;
        }
        let workspace = workspace.to_string();
        write_catalog(self.clone(), actor, move |connection, actor| {
            let Actor::Account { issuer, .. } = actor else {
                return Ok(Err(CatalogWriteError::Forbidden("Sign in to manage workspace members")));
            };
            if !administrator(connection, actor, &workspace)? {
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
                    // WHY: Both backends serialize catalog writes. An update followed by
                    // an insert also works with policy-protected PostgreSQL views.
                    if connection.execute(
                        "UPDATE workspace_memberships SET role = $1 WHERE workspace_id = $2 AND issuer = $3 AND subject = $4",
                        params![role, workspace, issuer, input.subject],
                    )? == 0 && connection.execute(
                        "INSERT INTO workspace_memberships (workspace_id, issuer, subject, role)
                         SELECT id, $1, $2, $3 FROM workspaces WHERE id = $4",
                        params![issuer, input.subject, role, workspace],
                    )? == 0 {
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

    async fn create_workspace_as(&self, actor: &Actor, name: &str) -> CatalogWrite<Uuid> {
        if !self.can_create(actor) {
            return Err(CatalogWriteError::Forbidden(
                "Your account cannot create a workspace",
            ));
        }
        let name = name.to_owned();
        write_catalog(self.clone(), actor, move |database, _| {
            let id = database.query_row(
                "INSERT INTO workspaces (id, name) VALUES ($1, $2) RETURNING id",
                params![Uuid::new_v4().to_string(), name],
                |row| row.get::<String>(0),
            )?;
            Ok(Ok(Uuid::parse_str(&id)?))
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
        let managed = self.workspace_policy().is_some();
        let may_assign = if managed {
            matches!(actor, Actor::Account { .. })
        } else {
            actor.is_operator()
        };
        if !may_assign {
            return Err(super::assignment_forbidden());
        }
        if !managed
            && !controllers.iter().any(|controller| {
                controller
                    .control_group_ids
                    .contains(&input.control_group_id)
            })
        {
            return Err(CatalogWriteError::NotFound("Control group unavailable"));
        }
        write_catalog(self.clone(), actor, move |database, _| {
            let workspace_id = workspace.to_string();
            // WHY: An inventory authority checks organizer access before revealing
            // whether an assignment target exists, including offline arms.
            if !managed
                && database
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
            if database.execute(
                "UPDATE arm_assignments SET workspace_id = $1 WHERE arm_id = $2",
                params![workspace_id, input.control_group_id],
            )? == 0
            {
                database.execute(
                    "INSERT INTO arm_assignments (arm_id, workspace_id) VALUES ($1, $2)",
                    params![input.control_group_id, workspace_id],
                )?;
            }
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
        let controllers = controllers.to_vec();
        let alias = alias.to_owned();
        write_catalog(self.clone(), actor, move |database, actor| {
            let workspace = workspace.to_string();
            let robot_id = robot_id.to_string();
            let view = catalog_view(database, actor, &controllers)?;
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
            if database.execute(
                "UPDATE robot_aliases SET alias = $1 WHERE workspace_id = $2 AND robot_id = $3 AND issuer = $4 AND subject = $5",
                params![alias, workspace, robot_id, issuer, subject],
            )? == 0 {
                database.execute(
                    "INSERT INTO robot_aliases (workspace_id, robot_id, issuer, subject, alias)
                     VALUES ($1, $2, $3, $4, $5)",
                    params![workspace, robot_id, issuer, subject, alias],
                )?;
            }
            Ok(Ok(()))
        })
        .await
    }
}

fn visible_workspaces(database: &Connection, actor: &Actor) -> Result<Vec<WorkspaceMembership>> {
    let membership = |row: crate::database::Row<'_>| {
        let role = match row.get::<String>(2)?.as_str() {
            "admin" => WorkspaceRole::Admin,
            "member" => WorkspaceRole::Member,
            _ => anyhow::bail!("Unrecognized workspace role"),
        };
        Ok(WorkspaceMembership {
            workspace: WorkspaceSummary {
                id: row.get(0)?,
                name: row.get(1)?,
            },
            role,
        })
    };
    // INVARIANT: Only the built-in operator can bypass membership. A scoped
    // deployment supplies effective roles even for instance administrators.
    if actor.is_operator() && !database.external_inventory() {
        return database.query_all(
            "SELECT id, name, 'admin' FROM workspaces ORDER BY name, id",
            params![],
            membership,
        );
    }
    let Some((issuer, subject)) = actor.principal() else {
        return Ok(Vec::new());
    };
    database.query_all(
        "SELECT w.id, w.name, m.role FROM workspaces w
         JOIN workspace_memberships m ON w.id = m.workspace_id
         WHERE m.issuer = $1 AND m.subject = $2 ORDER BY w.name, w.id",
        params![issuer, subject],
        membership,
    )
}

fn administrator(database: &Connection, actor: &Actor, workspace: &str) -> Result<bool> {
    Ok(visible_workspaces(database, actor)?
        .iter()
        .any(|membership| {
            membership.workspace.id == workspace && matches!(membership.role, WorkspaceRole::Admin)
        }))
}

fn catalog_view(
    database: &Connection,
    actor: &Actor,
    controllers: &[ControllerDescriptor],
) -> Result<CatalogView> {
    let view = CatalogView {
        workspaces: visible_workspaces(database, actor)?,
        control_groups: robots::read_assignments(database, controllers)?,
        robots: Vec::new(),
    };
    let robots = robots::read_identities(database, actor, controllers, &view)?;
    Ok(CatalogView::new(
        view.workspaces,
        view.control_groups,
        robots,
    ))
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
