use std::ffi::OsString;
use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use hebbian_rua::hosted::list_assigned_arms;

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
}

pub(super) async fn run(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let mut parsed = HostedArms::command()
        .no_binary_name(true)
        .get_matches_from(arguments);
    let arguments =
        HostedArms::from_arg_matches_mut(&mut parsed).unwrap_or_else(|error| error.exit());
    let result: Result<_, Failure> = async {
        let ArmsCommand::List { api_url } = arguments.command;
        let (origin, bearer) = hosted_session::resolve_account(api_url.as_deref()).await?;
        json_value(&list_assigned_arms(origin.as_str(), &bearer).await?)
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
    /// Remove this computer's saved RUA Cloud session.
    Logout,
}

pub(super) async fn run_auth(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let mut parsed = HostedAuth::command()
        .no_binary_name(true)
        .get_matches_from(arguments);
    let arguments =
        HostedAuth::from_arg_matches_mut(&mut parsed).unwrap_or_else(|error| error.exit());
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
