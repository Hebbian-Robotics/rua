use std::collections::HashSet;
use std::ffi::OsString;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    AssignWorkspaceArmRequest, AssignWorkspaceArmResponse, ControllerDescriptor,
    CreateWorkspaceResponse, WorkspaceArmAssignment, WorkspaceMembership,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx_core::{query::query, query_scalar::query_scalar};
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use uuid::Uuid;

use super::super::{
    Actor, CatalogArm, CatalogView, MembershipChange, UpdateWorkspaceMemberRequest,
    participant_error, workspace_unavailable,
};

#[derive(Clone)]
pub(super) struct PostgresCatalog {
    pool: PgPool,
    namespace: String,
}

#[derive(Deserialize)]
struct VisibleCatalog {
    workspaces: Vec<WorkspaceMembership>,
    arms: Vec<RegisteredArm>,
    robots: Vec<super::super::RobotIdentity>,
}

#[derive(Deserialize)]
struct RegisteredArm {
    id: String,
    name: String,
    workspace_id: Option<String>,
    controller_id: Option<String>,
    server_arm: Option<String>,
}

impl PostgresCatalog {
    pub(super) fn connect(runtime: &tokio::runtime::Handle, url: OsString) -> Result<Self> {
        let mut options = url
            .into_string()
            .ok()
            .and_then(|url| url.parse::<PgConnectOptions>().ok())
            .context("Invalid Postgres workspace settings")?;
        let loopback = options
            .get_host()
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback());
        // CONSTRAINT: Only a disposable loopback database may explicitly disable TLS.
        if !(loopback && matches!(options.get_ssl_mode(), PgSslMode::Disable)) {
            options = options.ssl_mode(PgSslMode::VerifyFull);
        }
        let namespace = std::env::var("RUA_WORKSPACE_POSTGRES_NAMESPACE")
            .context("The hosted workspace catalog requires RUA_WORKSPACE_POSTGRES_NAMESPACE")?;
        ensure!(
            !namespace.trim().is_empty(),
            "Workspace catalog namespace cannot be empty"
        );
        if let Some(configuration_namespace) = std::env::var_os("RUA_CONFIGURATION_NAMESPACE") {
            ensure!(
                configuration_namespace == namespace.as_str(),
                "Workspace catalog and managed configuration must use the same fleet namespace"
            );
        }
        let _runtime = runtime.enter();
        Ok(Self {
            pool: PgPoolOptions::new()
                .max_connections(8)
                .acquire_timeout(Duration::from_secs(3))
                .connect_lazy_with(options),
            namespace,
        })
    }

    pub(super) async fn verify_arm_key(&self, token: &str, issuer: &str) -> Result<Option<Actor>> {
        #[derive(Deserialize)]
        struct KeyOwner {
            subject: String,
            scope: super::super::tokens::TokenScope,
            arm: super::super::identity::ArmGrant,
        }
        let fingerprint = format!("{:x}", Sha256::digest(token.as_bytes()));
        let result = query_scalar::<_, Option<serde_json::Value>>(
            "SELECT rua_workspace_catalog.arm_key($1)",
        )
        .bind(fingerprint)
        .fetch_one(&self.pool)
        .await?;
        let Some(data) = result else {
            return Ok(None);
        };
        let key: KeyOwner = serde_json::from_value(data)?;
        Ok(Some(Actor::ApiToken {
            issuer: issuer.to_owned(),
            subject: key.subject,
            scope: key.scope,
            arm: Some(key.arm),
        }))
    }

    pub(super) async fn view(
        &self,
        actor: &Actor,
        controllers: &[ControllerDescriptor],
    ) -> Result<CatalogView> {
        let Some(caller) = account_subject(actor) else {
            return Ok(CatalogView::default());
        };
        let data = query_scalar::<_, serde_json::Value>(
            "SELECT rua_workspace_catalog.read_catalog($1::text::uuid, $2, $3)",
        )
        .bind(caller.to_string())
        .bind(actor.is_operator())
        .bind(&self.namespace)
        .fetch_one(&self.pool)
        .await?;
        let mut catalog: VisibleCatalog = serde_json::from_value(data)?;
        if let Actor::ApiToken {
            arm: Some(grant), ..
        } = actor
        {
            // INVARIANT: An arm credential never inherits the issuer's other arms or admin role.
            catalog
                .workspaces
                .retain(|entry| entry.workspace.id == grant.workspace_id);
            for membership in &mut catalog.workspaces {
                membership.role = hebbian_contracts::WorkspaceRole::Member;
            }
            catalog.arms.retain(|arm| {
                arm.id == grant.arm_id && arm.workspace_id.as_ref() == Some(&grant.workspace_id)
            });
            catalog.robots.retain(|robot| {
                robot.workspace_id == grant.workspace_id
                    && catalog
                        .arms
                        .iter()
                        .any(|arm| arm.controller_id.as_ref() == Some(&robot.controller_id))
            });
            for robot in &mut catalog.robots {
                robot.alias = None;
            }
        }
        let visible_workspace_ids: HashSet<_> = catalog
            .workspaces
            .iter()
            .map(|membership| membership.workspace.id.as_str())
            .collect();
        let project_arm = |arm: RegisteredArm| {
            let workspace_id = arm.workspace_id?;
            let controller_id = arm.controller_id?;
            let server_arm = arm.server_arm?;
            if !visible_workspace_ids.contains(workspace_id.as_str())
                || !controllers.iter().any(|controller| {
                    controller.id == controller_id && controller.arm_ids.contains(&server_arm)
                })
            {
                return None;
            }
            Some(CatalogArm {
                assignment: WorkspaceArmAssignment {
                    id: arm.id,
                    name: arm.name,
                    workspace_id,
                    controller_id: Some(controller_id),
                },
                server_arm,
            })
        };
        let arms = catalog.arms.into_iter().filter_map(project_arm).collect();
        Ok(CatalogView {
            workspaces: catalog.workspaces,
            arms,
            robots: catalog.robots,
        })
    }

    pub(super) async fn set_alias(
        &self,
        actor: &Actor,
        workspace: Uuid,
        robot: Uuid,
        alias: String,
    ) -> Response {
        let Some(caller) = account_subject(actor) else {
            return participant_error(StatusCode::FORBIDDEN, "Sign in to set a robot alias");
        };
        let result = query("SELECT rua_workspace_catalog.set_robot_alias($1::text::uuid, $2, $3::text::uuid, $4::text::uuid, $5)")
            .bind(caller.to_string())
            .bind(&self.namespace)
            .bind(workspace.to_string())
            .bind(robot.to_string())
            .bind(&alias)
            .execute(&self.pool).await;
        match result {
            Ok(_) => Json(hebbian_contracts::RobotAlias {
                robot_id: robot.to_string(),
                alias,
            })
            .into_response(),
            Err(error) => refused_write(&error),
        }
    }

    pub(super) async fn change_member_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: UpdateWorkspaceMemberRequest,
    ) -> Response {
        let (Some(caller), Ok(subject)) = (account_subject(actor), Uuid::parse_str(&input.subject))
        else {
            return participant_error(StatusCode::BAD_REQUEST, "Enter a valid Supabase account ID");
        };
        match self
            .change_member(caller, actor.is_operator(), workspace, subject, input.role)
            .await
        {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => refused_write(&error),
        }
    }

    pub(super) async fn create_workspace_as(&self, actor: &Actor, name: &str) -> Response {
        let Some(caller) = account_subject(actor) else {
            return participant_error(StatusCode::FORBIDDEN, "Sign in to create a workspace");
        };
        match self.create(caller, name).await {
            Ok(workspace_id) => (
                StatusCode::CREATED,
                Json(CreateWorkspaceResponse { workspace_id }),
            )
                .into_response(),
            Err(error) => refused_write(&error),
        }
    }

    pub(super) async fn assign_arm_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: AssignWorkspaceArmRequest,
    ) -> Response {
        let Some(caller) = account_subject(actor) else {
            return participant_error(StatusCode::FORBIDDEN, "Sign in to assign an arm");
        };
        match self.assign(caller, workspace, &input.arm_id).await {
            Ok(()) => Json(AssignWorkspaceArmResponse { assigned: true }).into_response(),
            Err(error) => refused_write(&error),
        }
    }

    pub(super) async fn create(
        &self,
        caller: Uuid,
        name: &str,
    ) -> Result<String, sqlx_core::Error> {
        query_scalar("SELECT rua_workspace_catalog.create_workspace($1::text::uuid, $2)::text")
            .bind(caller.to_string())
            .bind(name)
            .fetch_one(&self.pool)
            .await
    }

    pub(super) async fn assign(
        &self,
        caller: Uuid,
        workspace: Uuid,
        arm: &str,
    ) -> Result<(), sqlx_core::Error> {
        query("SELECT rua_workspace_catalog.assign_arm($1::text::uuid, $2, $3::text::uuid)")
            .bind(caller.to_string())
            .bind(arm)
            .bind(workspace.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn change_member(
        &self,
        caller: Uuid,
        operator: bool,
        workspace: Uuid,
        subject: Uuid,
        change: MembershipChange,
    ) -> Result<(), sqlx_core::Error> {
        let role = match change {
            MembershipChange::Admin => Some("admin"),
            MembershipChange::Member => Some("member"),
            MembershipChange::Remove => None,
        };
        query("SELECT rua_workspace_catalog.change_member($1::text::uuid, $2, $3::text::uuid, $4::text::uuid, $5)")
            .bind(caller.to_string())
            .bind(operator)
            .bind(workspace.to_string())
            .bind(subject.to_string())
            .bind(role)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

fn account_subject(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Account { subject, .. } | Actor::ApiToken { subject, .. } => {
            Uuid::parse_str(subject).ok()
        }
        Actor::Local => None,
    }
}

fn refused_write(error: &sqlx_core::Error) -> Response {
    let code = error
        .as_database_error()
        .and_then(sqlx_core::error::DatabaseError::code);
    match code.as_deref() {
        Some("42501") => participant_error(
            StatusCode::FORBIDDEN,
            "Your account cannot make this workspace change",
        ),
        Some("22023") => participant_error(StatusCode::BAD_REQUEST, "Invalid workspace change"),
        Some("PT404") => participant_error(
            StatusCode::NOT_FOUND,
            "Workspace, account, or arm unavailable",
        ),
        Some("23505") => participant_error(StatusCode::CONFLICT, "Workspace entry already exists"),
        Some("PT409") => {
            participant_error(StatusCode::CONFLICT, "Arm is unavailable for assignment")
        }
        _ => {
            tracing::error!(
                code = code.as_deref(),
                "Postgres workspace operation failed"
            );
            workspace_unavailable()
        }
    }
}
