use std::ffi::OsString;
use std::process::ExitCode;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use hebbian_rua::contracts::{SetRobotAliasRequest, WorkspaceMemberships, WorkspaceRobot};
use hebbian_rua::{ConnectOptions, Error, RuaClient};
use reqwest::{Method, redirect::Policy};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::hosted_session;
use crate::output::{Failure, json_value, print_compactable};

#[derive(Parser)]
#[command(
    name = "arms",
    bin_name = "rua arms",
    about = "Discover workspace robots, arms and controllers"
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
    /// List assigned arms and their stable IDs.
    List {
        /// The RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
    /// List the controllers available in this session.
    Controllers {
        /// The RUA API origin.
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
        let (origin, bearer) = hosted_session::resolve_workspace_account(api_url).await?;
        let client = directory_client(&origin, bearer.as_deref())?;
        match arguments.command {
            ArmsCommand::Robots { workspace, .. } => {
                let id = resolve_workspace(&client, &workspace).await?;
                json_value(&client.list_workspace_robots(&id.to_string()).await?)
            }
            ArmsCommand::Alias {
                workspace,
                robot,
                alias,
                ..
            } => {
                let id = resolve_workspace(&client, &workspace).await?;
                json_value(
                    &client
                        .set_robot_alias(
                            &id.to_string(),
                            &robot.to_string(),
                            &SetRobotAliasRequest { alias },
                        )
                        .await?,
                )
            }
            ArmsCommand::List { .. } => json_value(&client.list_arm_assignments().await?.arms),
            ArmsCommand::Controllers { .. } => json_value(&client.list_controllers().await?),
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
    /// Manage your account API tokens.
    Keys {
        #[command(subcommand)]
        command: KeyCommand,
    },
}

#[derive(Args)]
struct KeyOrigin {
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
    List(KeyOrigin),
    /// Create a key and print its token once.
    Create {
        #[command(flatten)]
        target: KeyOrigin,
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
        target: KeyOrigin,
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
    List {
        /// Print credential lookup and API timings to stderr.
        #[arg(long)]
        timings: bool,
    },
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
    let show_timings = matches!(
        &arguments.command,
        WorkspacesCommand::List { timings: true }
    );
    let credential_started = Instant::now();
    let account = hosted_session::resolve_workspace_account(arguments.api_url.as_deref()).await;
    let credential_elapsed = credential_started.elapsed();
    let is_workspace_list = matches!(&arguments.command, WorkspacesCommand::List { .. });
    if is_workspace_list
        && account.is_err()
        && (show_timings || credential_elapsed >= Duration::from_secs(1))
    {
        eprintln!(
            "Credential lookup: {:.0} ms",
            credential_elapsed.as_secs_f64() * 1_000.0
        );
    }
    let (origin, bearer) = account?;
    let bearer = bearer.as_deref();
    let client = directory_client(&origin, bearer)?;
    let (workspace, endpoint, payload) = match arguments.command {
        WorkspacesCommand::List { .. } => {
            let request_started = Instant::now();
            let workspaces = client.list_workspaces().await;
            let request_elapsed = request_started.elapsed();
            if show_timings || credential_elapsed + request_elapsed >= Duration::from_secs(1) {
                eprintln!(
                    "Credential lookup: {:.0} ms; Workspace API: {:.0} ms",
                    credential_elapsed.as_secs_f64() * 1_000.0,
                    request_elapsed.as_secs_f64() * 1_000.0
                );
            }
            return json_value(&workspaces?);
        }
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
        workspace_id = resolve_workspace(&client, &workspace).await?.to_string();
        segments.extend([workspace_id.as_str(), endpoint]);
    }
    let response = workspace_request(&origin, bearer, &segments, Some(payload)).await?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        return Ok(json!({}));
    }
    Ok(response.json().await.map_err(Error::from)?)
}

pub(super) fn directory_client(
    origin: &reqwest::Url,
    bearer: Option<&str>,
) -> Result<RuaClient, Error> {
    RuaClient::open_with_token(
        ConnectOptions {
            server: origin.to_string(),
            ..ConnectOptions::default()
        },
        bearer,
    )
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

async fn resolve_workspace(client: &RuaClient, selection: &str) -> Result<Uuid, Failure> {
    if let Ok(id) = Uuid::parse_str(selection) {
        return Ok(id);
    }
    let workspaces = client.list_workspaces().await?;
    Ok(select_workspace(&workspaces, selection)?)
}

fn select_workspace(workspaces: &WorkspaceMemberships, selection: &str) -> Result<Uuid, Error> {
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
    let (mut origin, bearer) = hosted_session::resolve_workspace_account(requested_origin).await?;
    let client = directory_client(&origin, bearer.as_deref())?;
    let workspace = resolve_workspace(&client, workspace).await?;
    let robots = client.list_workspace_robots(&workspace.to_string()).await?;
    let robot = select_robot(&robots, selection)?;
    origin.set_path("");
    if robot.shared_runtime {
        return Ok(origin.into());
    }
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
            || robot.id == selection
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

#[cfg(test)]
mod robot_selection_tests {
    use super::{WorkspaceMemberships, WorkspaceRobot, select_robot, select_workspace};
    use hebbian_rua::contracts::{
        RobotReadiness, RobotReservation, WorkspaceMembership, WorkspaceRole, WorkspaceSummary,
    };
    use uuid::Uuid;

    #[test]
    fn ambiguous_names_never_select_a_robot() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let robot = WorkspaceRobot {
            id: first.to_string(),
            workspace_id: Uuid::new_v4().to_string(),
            controller_id: "one".to_owned(),
            shared_runtime: false,
            alias: Some("picker".to_owned()),
            location_name: None,
            arms: Vec::new(),
            cameras: None,
            readiness: RobotReadiness::Offline,
            reservation: RobotReservation::Unknown,
            can_control: true,
        };
        let robots = [
            robot.clone(),
            WorkspaceRobot {
                id: second.to_string(),
                controller_id: "two".to_owned(),
                alias: None,
                location_name: Some("picker".to_owned()),
                ..robot
            },
        ];
        assert!(select_robot(&robots, "picker").is_err());
        assert_eq!(
            select_robot(&robots, &first.to_string()).unwrap().id,
            first.to_string()
        );
    }

    #[test]
    fn duplicate_workspace_names_require_the_uuid() {
        let workspaces = WorkspaceMemberships {
            workspaces: ["Lab", "lab"]
                .into_iter()
                .map(|name| WorkspaceMembership {
                    workspace: WorkspaceSummary {
                        id: Uuid::new_v4().to_string(),
                        name: name.into(),
                    },
                    role: WorkspaceRole::Member,
                })
                .collect(),
        };
        assert!(select_workspace(&workspaces, "LAB").is_err());
        assert!(select_workspace(&workspaces, "missing").is_err());
    }
}
