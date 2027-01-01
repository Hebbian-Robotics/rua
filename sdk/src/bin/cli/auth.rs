use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use hebbian_rua::{Error, RuaApi};
use reqwest::{Method, redirect::Policy};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::output::{Failure, print_result};
use crate::session;

#[derive(Parser)]
#[command(
    name = "auth",
    bin_name = "rua auth",
    about = "Sign in to a RUA account"
)]
struct Auth {
    #[command(subcommand)]
    command: AuthCommand,
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Open the browser and remember your account.
    Login {
        /// Origin that publishes the sign-in profile. Defaults to Hebbian RUA Cloud.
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
        /// Only return a token for this RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: String,
    },
    /// Remove this computer's saved sign-in.
    Logout,
    /// Manage your account API tokens.
    Keys {
        #[command(subcommand)]
        command: KeyCommand,
    },
}

#[derive(Args)]
struct AccountOrigin {
    /// Override the saved API origin.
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
    let (mut origin, bearer) = session::resolve_account(target.api_url.as_deref()).await?;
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

pub(super) async fn run(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let parsed = Auth::command()
        .no_binary_name(true)
        .get_matches_from(arguments);
    run_matches(&parsed).await
}

pub(super) async fn run_matches(parsed: &clap::ArgMatches) -> ExitCode {
    let arguments = Auth::from_arg_matches(parsed).unwrap_or_else(|error| error.exit());
    let result: Result<_, Failure> = async {
        Ok(match arguments.command {
            AuthCommand::Login { cloud_url } => {
                let api_origin = session::login(&cloud_url).await?;
                serde_json::json!({ "api_url": api_origin.as_str(), "signed_in": true })
            }
            AuthCommand::Status(target) => {
                let (origin, bearer) = session::resolve_account(target.api_url.as_deref()).await?;
                let api = RuaApi::open(origin.as_str(), Some(&bearer))?;
                let account = api.account_status().await?;
                json!({"signed_in": true, "api_url": origin.as_str(), "account": account})
            }
            AuthCommand::Token { api_url } => {
                let (bearer, expires_at) = session::account_token(&api_url).await?;
                serde_json::json!({ "access_token": bearer, "expires_at": expires_at })
            }
            AuthCommand::Keys { command } => manage_keys(command).await?,
            AuthCommand::Logout => {
                session::logout()?;
                serde_json::json!({ "signed_in": false })
            }
        })
    }
    .await;
    print_result(result)
}
pub(super) fn command() -> clap::Command {
    Auth::command()
}
