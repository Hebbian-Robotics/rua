use std::ffi::OsString;
use std::process::ExitCode;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use hebbian_rua::contracts::{SetRobotAliasRequest, WorkspaceMemberships};
use hebbian_rua::{Error, RuaApi};
use reqwest::{Method, redirect::Policy};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

use crate::hosted_session;
use crate::output::{Failure, json_value, print_compactable};
use crate::target::Target;

#[derive(Parser)]
#[command(
    name = "control-groups",
    bin_name = "rua control-groups",
    about = "Discover robots and the control groups assigned to your workspaces"
)]
struct HostedControlGroups {
    #[command(subcommand)]
    command: ControlGroupsCommand,
}

#[derive(Subcommand)]
enum ControlGroupsCommand {
    /// List the robots you can use, with your aliases.
    Robots {
        /// Only robots in this workspace, by name or ID.
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
    /// Set your personal alias for a robot.
    Alias {
        /// The robot's ID, current alias or location.
        #[arg(long)]
        robot: String,
        alias: String,
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
    /// List your workspaces' control groups and the robots that serve them.
    List {
        /// Only this workspace, by name or ID.
        #[arg(long)]
        workspace: Option<String>,
        /// The RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
}

pub(super) async fn run(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let parsed = HostedControlGroups::command()
        .no_binary_name(true)
        .get_matches_from(arguments);
    run_control_groups_matches(&parsed).await
}

pub(super) async fn run_control_groups_matches(parsed: &clap::ArgMatches) -> ExitCode {
    let arguments =
        HostedControlGroups::from_arg_matches(parsed).unwrap_or_else(|error| error.exit());
    let result: Result<_, Failure> = async {
        let api_url = match &arguments.command {
            ControlGroupsCommand::List { api_url, .. }
            | ControlGroupsCommand::Robots { api_url, .. }
            | ControlGroupsCommand::Alias { api_url, .. } => api_url.as_deref(),
        };
        let target = Target::resolve(api_url, None).await?;
        crate::target::with_api(&target.api_url, async |api| match arguments.command {
            ControlGroupsCommand::Robots { workspace, .. } => list_robots(api, workspace).await,
            ControlGroupsCommand::Alias { robot, alias, .. } => {
                let robot = crate::target::find_robot(api, Some(&robot)).await?;
                json_value(
                    &api.set_robot_alias(&robot.id, &SetRobotAliasRequest { alias })
                        .await?,
                )
            }
            ControlGroupsCommand::List { workspace, .. } => {
                let control_groups = match workspace {
                    Some(workspace) => {
                        let workspace_id = resolve_workspace(api, &workspace).await?.to_string();
                        api.list_workspace_control_groups(&workspace_id)
                            .await?
                            .control_groups
                    }
                    None => api.list_workspace_assignments().await?.control_groups,
                };
                json_value(&control_groups)
            }
        })
        .await
    }
    .await;
    print_result(result)
}

#[derive(Parser)]
#[command(name = "robot", about = "Manage robots in your workspaces")]
struct Robots {
    #[command(subcommand)]
    command: RobotCommand,
}

#[derive(Subcommand)]
enum RobotCommand {
    /// List the robots you can use, with your aliases.
    List {
        /// Only robots in this workspace, by name or ID.
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Register a robot and save its controller connection on this computer.
    #[cfg(unix)]
    Add(crate::enrollment::AddRobot),
}

pub(super) fn robot_command() -> clap::Command {
    Robots::command()
}

pub(super) async fn run_robot(matches: &clap::ArgMatches, target: &Target) -> ExitCode {
    let arguments = Robots::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    print_result(match arguments.command {
        RobotCommand::List { workspace } => {
            crate::target::with_api(&target.api_url, async |api| {
                list_robots(api, workspace).await
            })
            .await
        }
        #[cfg(unix)]
        RobotCommand::Add(arguments) => arguments.enroll(&target.api_url).await,
    })
}

async fn list_robots(api: &RuaApi, workspace: Option<String>) -> Result<Value, Failure> {
    let mut robots = api.list_robots().await?;
    if let Some(workspace) = workspace {
        let workspace = resolve_workspace(api, &workspace).await?.to_string();
        robots.retain(|robot| robot.workspace_id == workspace);
    }
    json_value(&robots)
}

/// Choose the robot later commands use, or show the current choice.
#[derive(Parser)]
#[command(
    name = "select",
    about = "Choose the robot later commands use on this API",
    long_about = "Choose the robot later commands use on this API. `rua select ROBOT` saves the robot's ID \
for the API. `rua select` shows the choice and the robots you can use. --robot and RUA_ROBOT override it."
)]
struct SelectRobot {
    /// The robot's ID, your alias for it, or its location.
    selection: Option<String>,
    /// Forget the saved robot.
    #[arg(long, conflicts_with = "selection")]
    clear: bool,
}

pub(super) fn select_command() -> clap::Command {
    SelectRobot::command()
}

/// `rua select --clear`, which runs before the saved choice is read.
pub(super) fn clear_selection() -> ExitCode {
    print_result(
        crate::target::clear()
            .map(|()| json!({ "robot": null }))
            .map_err(Failure::from),
    )
}

pub(super) async fn run_select(matches: &clap::ArgMatches, target: &Target) -> ExitCode {
    let arguments = SelectRobot::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    let result: Result<Value, Failure> = async {
        crate::target::with_api(&target.api_url, async |api| {
            let Some(selection) = arguments.selection.as_deref() else {
                return Ok(json!({
                    "api_url": target.api_url,
                    "robot": target.robot,
                    "available": api.list_robots().await?,
                }));
            };
            let robot = crate::target::find_robot(api, Some(selection)).await?;
            crate::target::save(&target.api_url, &robot.id)?;
            Ok(json!({ "api_url": target.api_url, "robot": robot }))
        })
        .await
    }
    .await;
    print_result(result)
}

#[derive(Parser)]
#[command(
    name = "auth",
    bin_name = "rua auth",
    about = "Sign in to Hebbian RUA Cloud"
)]
struct HostedAuth {
    #[command(subcommand)]
    command: AuthCommand,
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Open the browser and remember this Hebbian RUA Cloud account.
    Login {
        /// The dashboard or gateway origin that publishes the Hebbian RUA Cloud profile.
        #[arg(
            long,
            env = "RUA_CLOUD_URL",
            default_value = "https://app.hebbianrobotics.com"
        )]
        cloud_url: String,
    },
    /// Verify the current credentials and show the account without printing secrets.
    Status(AccountOrigin),
    /// Print a short-lived access token for a local client to consume.
    Token {
        /// Only return a token for this hosted RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: String,
    },
    /// Remove this computer's saved Hebbian RUA Cloud session.
    Logout,
    /// Manage your account API tokens.
    Keys {
        #[command(subcommand)]
        command: KeyCommand,
    },
}

#[derive(Args)]
struct AccountOrigin {
    /// Override the saved hosted API origin.
    #[arg(long, env = "RUA_API_URL")]
    api_url: Option<String>,
}

#[derive(Clone, Copy, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum KeyScope {
    Read,
    Control,
}

#[derive(Subcommand)]
enum KeyCommand {
    /// List metadata for your account tokens.
    List(AccountOrigin),
    /// Create a key and print its token once.
    Create {
        #[command(flatten)]
        target: AccountOrigin,
        /// A name that identifies the token.
        #[arg(long)]
        label: String,
        /// The key's access level.
        #[arg(long, value_enum, default_value = "read")]
        scope: KeyScope,
    },
    /// Revoke a key by its ID.
    Revoke {
        #[command(flatten)]
        target: AccountOrigin,
        key_id: Uuid,
    },
}

async fn manage_keys(command: KeyCommand) -> Result<Value, Failure> {
    let (target, method, key_id, body) = match command {
        KeyCommand::List(target) => (target, Method::GET, None, None),
        KeyCommand::Create {
            target,
            label,
            scope,
        } => (
            target,
            Method::POST,
            None,
            Some(json!({"label": label, "scope": scope})),
        ),
        KeyCommand::Revoke { target, key_id } => (target, Method::DELETE, Some(key_id), None),
    };
    let (mut origin, bearer) = hosted_session::resolve_account(target.api_url.as_deref()).await?;
    {
        let mut path = origin
            .path_segments_mut()
            .map_err(|()| Error::Connection("Invalid RUA API origin".into()))?;
        path.pop_if_empty().extend(["v1", "account", "api-tokens"]);
        if let Some(key) = key_id {
            path.push(&key.to_string());
        }
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(Error::from)?;
    let mut request = client.request(method, origin).bearer_auth(bearer);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = hebbian_rua::telemetry::execute(&client, request.build().map_err(Error::from)?)
        .await
        .map_err(Error::from)?;
    let status = response.status();
    if status.is_success() {
        return Ok(response.json().await.map_err(Error::from)?);
    }
    let detail = response.json::<Value>().await.ok().and_then(|body| {
        body.get("detail")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    Err(Error::Http {
        status: status.as_u16(),
        body: detail.unwrap_or_else(|| "RUA API key request failed".to_owned()),
    }
    .into())
}

pub(super) async fn run_auth(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let parsed = HostedAuth::command()
        .no_binary_name(true)
        .get_matches_from(arguments);
    run_auth_matches(&parsed).await
}

pub(super) async fn run_auth_matches(parsed: &clap::ArgMatches) -> ExitCode {
    let arguments = HostedAuth::from_arg_matches(parsed).unwrap_or_else(|error| error.exit());
    let result: Result<_, Failure> = async {
        Ok(match arguments.command {
            AuthCommand::Login { cloud_url } => {
                let api_origin = hosted_session::login(&cloud_url).await?;
                serde_json::json!({ "api_url": api_origin.as_str(), "signed_in": true })
            }
            AuthCommand::Status(target) => {
                let (origin, bearer) =
                    hosted_session::resolve_account(target.api_url.as_deref()).await?;
                let api = RuaApi::open(origin.as_str(), Some(&bearer))?;
                let account = api.account_status().await?;
                json!({"signed_in": true, "api_url": origin.as_str(), "account": account})
            }
            AuthCommand::Token { api_url } => {
                let (bearer, expires_at) = hosted_session::account_token(&api_url).await?;
                serde_json::json!({ "access_token": bearer, "expires_at": expires_at })
            }
            AuthCommand::Keys { command } => manage_keys(command).await?,
            AuthCommand::Logout => {
                hosted_session::logout()?;
                serde_json::json!({ "signed_in": false })
            }
        })
    }
    .await;
    print_result(result)
}

fn print_result(result: Result<serde_json::Value, Failure>) -> ExitCode {
    match result {
        Ok(control_groups) => {
            println!("{}", print_compactable(control_groups, true));
            ExitCode::SUCCESS
        }
        Err(failure) => {
            eprintln!("{}", print_compactable(failure.to_json(), true));
            failure.exit_code()
        }
    }
}

pub(super) fn auth_command() -> clap::Command {
    HostedAuth::command()
}

pub(super) fn control_groups_command() -> clap::Command {
    HostedControlGroups::command()
}

#[derive(Parser)]
#[command(name = "workspaces", about = "Inspect and manage workspaces")]
struct HostedWorkspaces {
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

pub(super) fn workspaces_command() -> clap::Command {
    HostedWorkspaces::command()
}

pub(super) async fn run_workspaces_matches(matches: &clap::ArgMatches) -> ExitCode {
    let arguments =
        HostedWorkspaces::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    print_result(run_workspace_command(arguments).await)
}

#[tracing::instrument(name = "rua.workspaces", target = "rua::client", skip_all)]
async fn run_workspace_command(arguments: HostedWorkspaces) -> Result<Value, Failure> {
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

async fn resolve_workspace(client: &RuaApi, selection: &str) -> Result<Uuid, Failure> {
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
