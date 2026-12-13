use std::collections::HashSet;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::StatusCode;
use axum::response::Response;
use hebbian_contracts::{ControllerDescriptor, WorkspaceArmAssignment, WorkspaceMembership};
use serde::Deserialize;
use sqlx_core::{query::query, query_scalar::query_scalar};
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use uuid::Uuid;

use super::{Actor, CatalogView, MembershipChange, participant_error, workspace_unavailable};

#[derive(Clone)]
pub(in super::super) struct PostgresCatalog(PgPool);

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
    pub(in super::super) fn configured(runtime: &tokio::runtime::Handle) -> Result<Option<Self>> {
        let Some(url) = std::env::var_os("RUA_WORKSPACE_POSTGRES_URL") else {
            return Ok(None);
        };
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
        Ok(Some(Self(
            PgPoolOptions::new()
                .max_connections(8)
                .acquire_timeout(Duration::from_secs(3))
                .connect_lazy_with(options),
        )))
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
        let (assigned, unassigned): (Vec<_>, Vec<_>) = catalog
            .arms
            .into_iter()
            .filter(|arm| match arm.workspace_id.as_deref() {
                Some(workspace_id) => visible_workspace_ids.contains(workspace_id),
                None => actor.is_operator(),
            })
            .partition(|arm| arm.workspace_id.is_some());
        let project_arm = |arm: CatalogArm| {
            let controller = controllers
                .iter()
                .find(|controller| controller.arm_ids.contains(&arm.id))?;
            Some(WorkspaceArmAssignment {
                id: arm.id,
                name: arm.name,
                workspace_id: arm.workspace_id.unwrap_or_default(),
                controller_id: Some(controller.id.clone()),
            })
        };
        Ok(CatalogView {
            workspaces: catalog.workspaces,
            arms: assigned.into_iter().filter_map(project_arm).collect(),
            unassigned: unassigned.into_iter().filter_map(project_arm).collect(),
        })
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

pub(super) fn account_subject(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Account { subject, .. } | Actor::ApiToken { subject, .. } => {
            Uuid::parse_str(subject).ok()
        }
        Actor::Local => None,
    }
}

pub(super) fn refused_write(error: &sqlx_core::Error) -> Response {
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
