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
            ArmsCommand::List { api_url } | ArmsCommand::Controllers { api_url } => {
                api_url.as_deref()
            }
        };
        let (origin, bearer) = hosted_session::resolve_account(api_url).await?;
        match arguments.command {
            ArmsCommand::List { .. } => {
                json_value(&list_assigned_arms(origin.as_str(), &bearer).await?)
            }
            ArmsCommand::Controllers { .. } => {
                let (client, _) = RuaClient::open_with_token(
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
        /// The hosted RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: String,
        /// The Supabase project origin.
        #[arg(long, env = "RUA_AUTH_URL")]
        auth_url: String,
        /// The registered RUA CLI OAuth client ID.
        #[arg(long, env = "RUA_OAUTH_CLIENT_ID")]
        client_id: uuid::Uuid,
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
            AuthCommand::Login {
                api_url,
                auth_url,
                client_id,
            } => {
                let api_origin = hosted_session::login(&api_url, &auth_url, client_id).await?;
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
