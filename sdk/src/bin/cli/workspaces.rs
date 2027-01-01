use crate::output::{Failure, json_value, print_result};
use crate::target::Target;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use hebbian_rua::contracts::WorkspaceMemberships;
use hebbian_rua::{Error, RuaApi};
use serde::Serialize;
use serde_json::{Value, json};
use std::process::ExitCode;
use uuid::Uuid;

#[derive(Parser)]
#[command(name = "workspaces", about = "Inspect and manage workspaces")]
struct Workspaces {
    /// API origin of the target Rua instance.
    #[arg(long, global = true, env = "RUA_API_URL")]
    api_url: Option<String>,
    #[command(subcommand)]
    command: WorkspacesCommand,
}

#[derive(Subcommand)]
enum WorkspacesCommand {
    /// List available workspaces.
    List,
    /// Create a workspace.
    Create { name: String },
    /// Assign a control group to a workspace by name or ID.
    AssignControlGroup {
        workspace: String,
        control_group_id: String,
    },
    /// Invite an email on an instance that supports email invitations.
    Invite { workspace: String, email: String },
    /// Grant workspace access to an identity provider subject.
    SetMember {
        workspace: String,
        subject: String,
        role: MemberRole,
    },
    /// Remove an identity provider subject's membership.
    RemoveMember { workspace: String, subject: String },
}

#[derive(Clone, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum MemberRole {
    Admin,
    Member,
}

pub(super) fn command() -> clap::Command {
    Workspaces::command()
}

pub(super) async fn run_matches(matches: &clap::ArgMatches) -> ExitCode {
    let arguments = Workspaces::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    print_result(run_workspace_command(arguments).await)
}

#[tracing::instrument(name = "rua.workspaces", target = "rua::client", skip_all)]
async fn run_workspace_command(arguments: Workspaces) -> Result<Value, Failure> {
    let target = Target::resolve(arguments.api_url.as_deref(), None).await?;
    crate::target::with_api(&target.api_url, async |api| {
        let (workspace, endpoint, payload) = match arguments.command {
            WorkspacesCommand::List => return json_value(&api.list_workspaces().await?),
            WorkspacesCommand::Create { name } => (
                None,
                None,
                json!(hebbian_rua::contracts::CreateWorkspaceRequest { name }),
            ),
            WorkspacesCommand::AssignControlGroup {
                workspace,
                control_group_id,
            } => (
                Some(workspace),
                Some("control-groups"),
                json!(hebbian_rua::contracts::AssignWorkspaceControlGroupRequest {
                    control_group_id
                }),
            ),
            WorkspacesCommand::Invite { workspace, email } => (
                Some(workspace),
                Some("email-invites"),
                json!({ "email": email }),
            ),
            WorkspacesCommand::SetMember {
                workspace,
                subject,
                role,
            } => (
                Some(workspace),
                Some("members"),
                json!({ "subject": subject, "role": role }),
            ),
            WorkspacesCommand::RemoveMember { workspace, subject } => (
                Some(workspace),
                Some("members"),
                json!({ "subject": subject, "role": "remove" }),
            ),
        };
        let mut segments = vec!["v1", "workspaces"];
        let workspace_id;
        if let (Some(workspace), Some(endpoint)) = (workspace, endpoint) {
            workspace_id = resolve_workspace(api, &workspace).await?.to_string();
            segments.extend([workspace_id.as_str(), endpoint]);
        }
        let reply = api
            .send_json(reqwest::Method::POST, &segments, Some(&payload))
            .await
            .map_err(sign_in_hint)?;
        Ok(reply.unwrap_or_else(|| json!({})))
    })
    .await
}

/// A local API refuses an unauthenticated account request only when it is shared.
fn sign_in_hint(error: Error) -> Failure {
    match error {
        Error::Http { status: 401, .. } if crate::read_bearer_token().ok().flatten().is_none() => {
            Error::Connection("Run rua auth login to use this RUA API".into()).into()
        }
        error @ (Error::Connection(_)
        | Error::Refused { .. }
        | Error::Incomplete { .. }
        | Error::Timeout(_)
        | Error::CameraUnavailable { .. }
        | Error::FrameTooLarge(_)
        | Error::Http { .. }
        | Error::RobotSelection(_)) => error.into(),
    }
}

pub(super) async fn resolve_workspace(client: &RuaApi, selection: &str) -> Result<Uuid, Failure> {
    if let Ok(id) = Uuid::parse_str(selection) {
        return Ok(id);
    }
    let workspaces = client.list_workspaces().await?;
    Ok(select_workspace(&workspaces, selection)?)
}

pub(super) fn select_workspace(
    workspaces: &WorkspaceMemberships,
    selection: &str,
) -> Result<Uuid, Error> {
    let mut matches = workspaces
        .workspaces
        .iter()
        .filter(|membership| membership.workspace.name.eq_ignore_ascii_case(selection));
    let workspace = matches.next().ok_or_else(|| {
        Error::Connection(
            "Workspace name not found. Run `rua workspaces list` to see your workspaces.".into(),
        )
    })?;
    if matches.next().is_some() {
        return Err(Error::Connection(
            "Workspace name is ambiguous. Select it using its UUID from `rua workspaces list`."
                .into(),
        ));
    }
    Uuid::parse_str(&workspace.workspace.id)
        .map_err(|_| Error::Connection("Invalid workspace ID returned by server".into()))
}

#[cfg(test)]
mod workspace_selection_tests {
    use super::resolve_workspace;
    use hebbian_rua::RuaApi;
    use uuid::Uuid;

    #[tokio::test]
    async fn workspace_resolution_prefers_uuids_and_rejects_ambiguous_names()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::{Json, Router, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let unique = Uuid::new_v4();
        let memberships = serde_json::json!({
            "workspaces": [
                {"workspace": {"id": first.to_string(), "name": "Lab"}, "role": "member"},
                {"workspace": {"id": second.to_string(), "name": "lab"}, "role": "member"},
                {"workspace": {"id": unique.to_string(), "name": "Observatory"}, "role": "member"},
            ]
        });
        let lookups = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&lookups);
        let app = Router::new().route(
            "/v1/workspaces",
            get(move || {
                let counted = std::sync::Arc::clone(&counted);
                async move {
                    counted.fetch_add(1, Ordering::AcqRel);
                    Json(memberships)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let api_url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let api = RuaApi::open(&api_url, Some("account-token"))?;

        let bypass = Uuid::new_v4();
        assert_eq!(
            resolve_workspace(&api, &bypass.to_string()).await.unwrap(),
            bypass
        );
        assert_eq!(
            lookups.load(Ordering::Acquire),
            0,
            "an exact UUID never needs the name lookup"
        );

        assert_eq!(
            resolve_workspace(&api, "observatory").await.unwrap(),
            unique
        );
        let ambiguous = resolve_workspace(&api, "LAB")
            .await
            .expect_err("duplicate names cannot select a workspace");
        assert!(
            format!("{ambiguous:?}").contains("ambiguous"),
            "{ambiguous:?}"
        );
        let missing = resolve_workspace(&api, "missing")
            .await
            .expect_err("an unknown name cannot select a workspace");
        assert!(format!("{missing:?}").contains("not found"), "{missing:?}");
        server.abort();
        Ok(())
    }
}
