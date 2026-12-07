use std::ffi::OsString;
use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use hebbian_rua::Error;
use hebbian_rua::hosted::list_assigned_arms;

use crate::output::{Failure, json_value, print_compactable};
use crate::read_bearer_token;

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
        api_url: String,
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
        let bearer = read_bearer_token()?.ok_or_else(|| {
            Error::Connection("Set HEBBIAN_RUA_BEARER_TOKEN to your account access token".into())
        })?;
        json_value(&list_assigned_arms(&api_url, &bearer).await?)
    }
    .await;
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
