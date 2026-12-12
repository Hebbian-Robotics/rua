//! Local build metadata and comparison with a RUA server's version endpoint.

use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use hebbian_rua::Error;
use hebbian_rua::contracts::ServerVersion;
use serde_json::json;

use super::commands::{CLI_BUILD_COMMIT, CLI_PACKAGE_VERSION, CLI_VERSION};
use super::output::Failure;

pub(super) fn command() -> Command {
    Command::new("version")
        .about("Print the local CLI build version")
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print machine-readable build metadata"),
        )
        .arg(
            Arg::new("check-server")
                .long("check-server")
                .action(ArgAction::SetTrue)
                .help("Compare source commits with the server selected by --server"),
        )
}

pub(super) async fn run(arguments: &ArgMatches, server_url: &str) -> ExitCode {
    let cli = json!({ "version": CLI_PACKAGE_VERSION, "commit": CLI_BUILD_COMMIT });
    let print_json = arguments.get_flag("json");
    if !arguments.get_flag("check-server") {
        if print_json {
            println!("{cli}");
        } else {
            println!("rua {}", CLI_VERSION.as_str());
        }
        return ExitCode::SUCCESS;
    }

    let server = match fetch_server_version(server_url).await {
        Ok(server) => server,
        Err(error) => {
            let failure = Failure::from(error);
            eprintln!("{}", failure.to_json());
            return failure.exit_code();
        }
    };
    let comparison = match (CLI_BUILD_COMMIT, server.commit.as_deref()) {
        (Some(cli_commit), Some(server_commit)) if cli_commit == server_commit => "match",
        (Some(_), Some(_)) => "mismatch",
        _ => "unknown",
    };

    if print_json {
        println!(
            "{}",
            json!({ "cli": cli, "server": server, "comparison": comparison })
        );
    } else {
        println!("CLI     {}", CLI_VERSION.as_str());
        println!(
            "Server  {} (commit {})",
            server.version,
            server.commit.as_deref().unwrap_or("unknown"),
        );
        println!("Source commits: {comparison}");
    }
    ExitCode::from(u8::from(comparison != "match"))
}

async fn fetch_server_version(server_url: &str) -> Result<ServerVersion, Error> {
    let mut endpoint = reqwest::Url::parse(server_url)
        .map_err(|error| Error::Connection(format!("Invalid server URL: {error}")))?;
    endpoint
        .path_segments_mut()
        .map_err(|()| Error::Connection("Expected an HTTP server URL".into()))?
        .pop_if_empty()
        .push("version");
    endpoint.set_fragment(None);
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?
        .get(endpoint)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}
