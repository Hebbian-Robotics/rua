use std::collections::HashSet;
use std::ffi::OsString;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hebbian_contracts::{
    AssignWorkspaceArmRequest, AssignWorkspaceArmResponse, ControllerDescriptor,
    CreateWorkspaceResponse, WorkspaceArmAssignment, WorkspaceMembership,
};
use serde::Deserialize;
use sqlx_core::{query::query, query_scalar::query_scalar};
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use uuid::Uuid;

use super::super::{
    Actor, CatalogView, MembershipChange, UpdateMember, participant_error, workspace_unavailable,
};

#[derive(Clone)]
pub(super) struct PostgresCatalog(PgPool);

#[derive(Deserialize)]
struct VisibleCatalog {
    workspaces: Vec<WorkspaceMembership>,
    arms: Vec<CatalogArm>,
}

#[derive(Deserialize)]
struct CatalogArm {
    id: String,
    name: String,
    workspace_id: Option<String>,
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
        let _runtime = runtime.enter();
        Ok(Self(
            PgPoolOptions::new()
                .max_connections(8)
                .acquire_timeout(Duration::from_secs(3))
                .connect_lazy_with(options),
        ))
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
            "SELECT rua_workspace_catalog.read_catalog($1::text::uuid, $2)",
        )
        .bind(caller.to_string())
        .bind(actor.is_operator())
        .fetch_one(&self.0)
        .await?;
        let catalog: VisibleCatalog = serde_json::from_value(data)?;
        let visible_workspace_ids: HashSet<_> = catalog
            .workspaces
            .iter()
            .map(|membership| membership.workspace.id.as_str())
            .collect();
        let project_arm = |arm: CatalogArm| {
            let workspace_id = arm.workspace_id?;
            if !visible_workspace_ids.contains(workspace_id.as_str()) {
                return None;
            }
            let controller = controllers
                .iter()
                .find(|controller| controller.arm_ids.contains(&arm.id))?;
            Some(WorkspaceArmAssignment {
                id: arm.id,
                name: arm.name,
                workspace_id,
                controller_id: Some(controller.id.clone()),
            })
        };
        let arms = catalog.arms.into_iter().filter_map(project_arm).collect();
        Ok(CatalogView {
            workspaces: catalog.workspaces,
            arms,
        })
    }

    pub(super) async fn change_member_as(
        &self,
        actor: &Actor,
        workspace: Uuid,
        input: UpdateMember,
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
            .fetch_one(&self.0)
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
            .execute(&self.0)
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
            .execute(&self.0)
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
