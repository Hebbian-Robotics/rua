use std::ffi::OsString;
use std::process::ExitCode;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use hebbian_rua::hosted::list_assigned_arms;
use hebbian_rua::{ConnectOptions, Error, RuaClient};
use reqwest::{Method, redirect::Policy};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

use crate::hosted_session;
use crate::output::{Failure, json_value, print_compactable};

#[derive(Parser)]
#[command(
    name = "arms",
    bin_name = "rua arms",
    about = "Find assigned hosted arms"
)]
struct HostedArms {
    #[command(subcommand)]
    command: ArmsCommand,
}

#[derive(Subcommand)]
enum ArmsCommand {
    /// List robots and your aliases in a workspace.
    Robots {
        #[arg(long)]
        workspace: String,
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
    /// Set your personal alias for a robot.
    Alias {
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        robot: Uuid,
        alias: String,
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
    /// List the arms available to the signed-in account.
    List {
        /// The hosted RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
    /// List the controllers the signed-in account can operate.
    Controllers {
        /// The hosted RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
}

pub(super) async fn run(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let parsed = HostedArms::command()
        .no_binary_name(true)
        .get_matches_from(arguments);
    run_arms_matches(&parsed).await
}

pub(super) async fn run_arms_matches(parsed: &clap::ArgMatches) -> ExitCode {
    let arguments = HostedArms::from_arg_matches(parsed).unwrap_or_else(|error| error.exit());
    let result: Result<_, Failure> = async {
        let api_url = match &arguments.command {
            ArmsCommand::List { api_url }
            | ArmsCommand::Controllers { api_url }
            | ArmsCommand::Robots { api_url, .. }
            | ArmsCommand::Alias { api_url, .. } => api_url.as_deref(),
        };
        let (origin, bearer) = if matches!(arguments.command, ArmsCommand::List { .. }) {
            hosted_session::resolve_workspace_account(api_url).await?
        } else {
            let (origin, bearer) = hosted_session::resolve_account(api_url).await?;
            (origin, Some(bearer))
        };
        let Some(bearer) = bearer else {
            let response =
                workspace_request(&origin, None, &["v1", "arm-assignments"], None).await?;
            let assignments: hebbian_rua::contracts::WorkspaceArmAssignments =
                response.json().await.map_err(Error::from)?;
            return json_value(&assignments.arms);
        };
        match arguments.command {
            ArmsCommand::Robots { workspace, .. } => {
                let workspace = resolve_workspace(&origin, Some(&bearer), &workspace).await?;
                robot_api(origin, &bearer, workspace, None).await
            }
            ArmsCommand::Alias {
                workspace,
                robot,
                alias,
                ..
            } => {
                let workspace = resolve_workspace(&origin, Some(&bearer), &workspace).await?;
                robot_api(origin, &bearer, workspace, Some((robot, alias))).await
            }
            ArmsCommand::List { .. } => {
                json_value(&list_assigned_arms(origin.as_str(), &bearer).await?)
            }
            ArmsCommand::Controllers { .. } => {
                let client = RuaClient::open_with_token(
                    ConnectOptions {
                        server: origin.into(),
                        ..ConnectOptions::default()
                    },
                    Some(&bearer),
                )?;
                json_value(&client.list_controllers().await?)
            }
        }
    }
    .await;
    print_result(result)
}

#[derive(Parser)]
#[command(name = "auth", bin_name = "rua auth", about = "Sign in to RUA Cloud")]
struct HostedAuth {
    #[command(subcommand)]
    command: AuthCommand,
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Open the browser and remember this RUA Cloud account.
    Login {
        /// The dashboard or gateway origin that publishes the RUA Cloud profile.
        #[arg(
            long,
            alias = "api-url",
            env = "RUA_CLOUD_URL",
            default_value = "https://app.hebbianrobotics.com"
        )]
        cloud_url: String,
    },
    /// Print a short-lived access token for a local client to consume.
    Token {
        /// Only return a token for this hosted RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: String,
    },
    /// Remove this computer's saved RUA Cloud session.
    Logout,
    /// Manage scoped API keys for an arm in your workspace.
    Keys {
        #[command(subcommand)]
        command: KeyCommand,
    },
}

#[derive(Args)]
struct KeyWorkspace {
    /// The workspace ID returned by the hosted API.
    #[arg(long)]
    workspace: Uuid,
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
    /// List metadata for a workspace's keys.
    List(KeyWorkspace),
    /// Create a key and print its token once.
    Create {
        #[command(flatten)]
        target: KeyWorkspace,
        /// The assigned arm ID.
        #[arg(long)]
        arm: String,
        /// A name that identifies the key in workspace management.
        #[arg(long)]
        label: String,
        /// The key's access level.
        #[arg(long, value_enum, default_value = "read")]
        scope: KeyScope,
    },
    /// Revoke a key by its ID.
    Revoke {
        #[command(flatten)]
        target: KeyWorkspace,
        key_id: Uuid,
    },
}

async fn manage_keys(command: KeyCommand) -> Result<Value, Failure> {
    let (target, method, key_id, body) = match command {
        KeyCommand::List(target) => (target, Method::GET, None, None),
        KeyCommand::Create {
            target,
            arm,
            label,
            scope,
        } => (
            target,
            Method::POST,
            None,
            Some(json!({"arm_id": arm, "label": label, "scope": scope})),
        ),
        KeyCommand::Revoke { target, key_id } => (target, Method::POST, Some(key_id), None),
    };
    let (mut origin, bearer) = hosted_session::resolve_account(target.api_url.as_deref()).await?;
    {
        let mut path = origin
            .path_segments_mut()
            .map_err(|()| Error::Connection("Invalid RUA API origin".into()))?;
        path.pop_if_empty().extend([
            "v1",
            "workspaces",
            &target.workspace.to_string(),
            "api-keys",
        ]);
        if let Some(key) = key_id {
            path.extend([&key.to_string(), "revoke"]);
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
    let response = request.send().await.map_err(Error::from)?;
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
        Ok(arms) => {
            println!("{}", print_compactable(arms, true));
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

pub(super) fn arms_command() -> clap::Command {
    HostedArms::command()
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
    /// Assign an arm to a workspace by name or ID.
    AssignArm { workspace: String, arm_id: String },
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

async fn run_workspace_command(arguments: HostedWorkspaces) -> Result<Value, Failure> {
    let (origin, bearer) =
        hosted_session::resolve_workspace_account(arguments.api_url.as_deref()).await?;
    let bearer = bearer.as_deref();
    let (workspace, endpoint, payload) = match arguments.command {
        WorkspacesCommand::List => return json_value(&list_workspaces(&origin, bearer).await?),
        WorkspacesCommand::Create { name } => (
            None,
            None,
            json!(hebbian_rua::contracts::CreateWorkspaceRequest { name }),
        ),
        WorkspacesCommand::AssignArm { workspace, arm_id } => (
            Some(workspace),
            Some("arms"),
            json!(hebbian_rua::contracts::AssignWorkspaceArmRequest { arm_id }),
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
        workspace_id = resolve_workspace(&origin, bearer, &workspace)
            .await?
            .to_string();
        segments.extend([workspace_id.as_str(), endpoint]);
    }
    let response = workspace_request(&origin, bearer, &segments, Some(payload)).await?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        return Ok(json!({}));
    }
    Ok(response.json().await.map_err(Error::from)?)
}

#[derive(serde::Deserialize, serde::Serialize)]
struct WorkspaceList {
    workspaces: Vec<WorkspaceMembership>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct WorkspaceMembership {
    workspace: Workspace,
    role: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Workspace {
    id: Uuid,
    name: String,
}

async fn list_workspaces(
    origin: &reqwest::Url,
    bearer: Option<&str>,
) -> Result<WorkspaceList, Failure> {
    let response = workspace_request(origin, bearer, &["v1", "workspaces"], None).await?;
    Ok(response.json().await.map_err(Error::from)?)
}

async fn workspace_request(
    origin: &reqwest::Url,
    bearer: Option<&str>,
    segments: &[&str],
    body: Option<Value>,
) -> Result<reqwest::Response, Failure> {
    let mut url = origin.clone();
    url.path_segments_mut()
        .map_err(|()| Error::Connection("Invalid RUA API origin".into()))?
        .pop_if_empty()
        .extend(segments);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(Error::from)?;
    let mut request = match body {
        Some(body) => client.post(url).json(&body),
        None => client.get(url),
    };
    if let Some(bearer) = bearer {
        request = request.bearer_auth(bearer);
    }
    let response = request.send().await.map_err(Error::from)?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED && bearer.is_none() {
        return Err(Error::Connection("Run rua auth login to use this RUA API".into()).into());
    }
    if !status.is_success() {
        let detail = response.json::<Value>().await.ok().and_then(|body| {
            body.get("detail")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        return Err(Error::Http {
            status: status.as_u16(),
            body: detail.unwrap_or_else(|| "Workspace request failed".into()),
        }
        .into());
    }
    Ok(response)
}

async fn resolve_workspace(
    origin: &reqwest::Url,
    bearer: Option<&str>,
    selection: &str,
) -> Result<Uuid, Failure> {
    if let Ok(id) = Uuid::parse_str(selection) {
        return Ok(id);
    }
    let workspaces = list_workspaces(origin, bearer).await?;
    Ok(select_workspace(&workspaces, selection)?)
}

fn select_workspace(workspaces: &WorkspaceList, selection: &str) -> Result<Uuid, Error> {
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
    Ok(workspace.workspace.id)
}

#[derive(serde::Deserialize)]
struct WorkspaceRobot {
    id: Uuid,
    controller_id: String,
    alias: Option<String>,
    location_name: Option<String>,
}

pub(super) async fn resolve_robot(
    api_url: &str,
    server_is_explicit: bool,
    workspace: &str,
    selection: &str,
) -> Result<String, Failure> {
    let configured_api = std::env::var("RUA_API_URL")
        .ok()
        .map(|value| hebbian_rua::hosted::parse_origin(&value))
        .transpose()?;
    let server_origin = if server_is_explicit {
        let mut server = reqwest::Url::parse(api_url)
            .map_err(|_| Error::Connection("Invalid server URL".into()))?;
        if !server.username().is_empty()
            || server.password().is_some()
            || server.query().is_some()
            || server.fragment().is_some()
        {
            return Err(Error::Connection("Invalid server URL".into()).into());
        }
        server.set_path("/");
        Some(hebbian_rua::hosted::parse_origin(server.as_str())?)
    } else {
        None
    };
    if let (Some(server), Some(configured)) = (&server_origin, &configured_api)
        && server != configured
    {
        return Err(
            Error::Connection("The server and RUA_API_URL use different origins".into()).into(),
        );
    }
    let requested_origin = server_origin
        .as_ref()
        .or(configured_api.as_ref())
        .map(reqwest::Url::as_str);
    let (mut origin, bearer) = hosted_session::resolve_account(requested_origin).await?;
    let workspace = resolve_workspace(&origin, Some(&bearer), workspace).await?;
    origin
        .path_segments_mut()
        .map_err(|()| Error::Connection("Invalid RUA API origin".into()))?
        .pop_if_empty()
        .extend(["v1", "workspaces", &workspace.to_string(), "robots"]);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(Error::from)?;
    let response = client
        .get(origin.clone())
        .bearer_auth(bearer)
        .send()
        .await
        .map_err(Error::from)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Http {
            status: status.as_u16(),
            body: "Unable to list workspace robots".into(),
        }
        .into());
    }
    let robots = response
        .json::<Vec<WorkspaceRobot>>()
        .await
        .map_err(Error::from)?;
    let robot = select_robot(&robots, selection)?;
    origin.set_path("");
    origin
        .path_segments_mut()
        .map_err(|()| Error::Connection("Invalid RUA API origin".into()))?
        .pop_if_empty()
        .extend(["v1", "controllers", &robot.controller_id]);
    Ok(origin.into())
}

fn select_robot<'a>(
    robots: &'a [WorkspaceRobot],
    selection: &str,
) -> Result<&'a WorkspaceRobot, Error> {
    let mut matches = robots.iter().filter(|robot| {
        robot.alias.as_deref() == Some(selection)
            || robot.location_name.as_deref() == Some(selection)
            || robot.id.to_string() == selection
    });
    let robot = matches.next().ok_or_else(|| {
        Error::Connection("Robot alias, location or ID not found in workspace".into())
    })?;
    if matches.next().is_some() {
        return Err(Error::Connection(
            "Robot selection is ambiguous. Change the conflicting alias or location name.".into(),
        ));
    }
    Ok(robot)
}

async fn robot_api(
    mut origin: reqwest::Url,
    bearer: &str,
    workspace: Uuid,
    update: Option<(Uuid, String)>,
) -> Result<Value, Failure> {
    {
        let mut path = origin
            .path_segments_mut()
            .map_err(|()| Error::Connection("Invalid RUA API origin".into()))?;
        path.pop_if_empty()
            .extend(["v1", "workspaces", &workspace.to_string(), "robots"]);
        if let Some((robot, _)) = &update {
            path.extend([&robot.to_string(), "alias"]);
        }
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(Error::from)?;
    let request = match update {
        Some((_, alias)) => client.post(origin).json(&json!({"alias": alias})),
        None => client.get(origin),
    };
    let response = request
        .bearer_auth(bearer)
        .send()
        .await
        .map_err(Error::from)?;
    let status = response.status();
    if !status.is_success() {
        let detail = response.json::<Value>().await.ok().and_then(|body| {
            body.get("detail")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        return Err(Error::Http {
            status: status.as_u16(),
            body: detail.unwrap_or_else(|| "Robot request failed".into()),
        }
        .into());
    }
    Ok(response.json().await.map_err(Error::from)?)
}

#[cfg(test)]
mod robot_selection_tests {
    use super::{
        Workspace, WorkspaceList, WorkspaceMembership, WorkspaceRobot, select_robot,
        select_workspace,
    };
    use uuid::Uuid;

    #[test]
    fn ambiguous_names_never_select_a_robot() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let robots = [
            WorkspaceRobot {
                id: first,
                controller_id: "one".into(),
                alias: Some("monet".into()),
                location_name: None,
            },
            WorkspaceRobot {
                id: second,
                controller_id: "two".into(),
                alias: None,
                location_name: Some("monet".into()),
            },
        ];
        assert!(select_robot(&robots, "monet").is_err());
        assert_eq!(select_robot(&robots, &first.to_string()).unwrap().id, first);
    }

    #[test]
    fn duplicate_workspace_names_require_the_uuid() {
        let workspaces = WorkspaceList {
            workspaces: ["Artists", "artists"]
                .into_iter()
                .map(|name| WorkspaceMembership {
                    workspace: Workspace {
                        id: Uuid::new_v4(),
                        name: name.into(),
                    },
                    role: "member".into(),
                })
                .collect(),
        };
        assert!(select_workspace(&workspaces, "ARTISTS").is_err());
        assert!(select_workspace(&workspaces, "missing").is_err());
    }
}
