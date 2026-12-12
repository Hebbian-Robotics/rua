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
    let print_json = arguments.get_flag("json");
    if !arguments.get_flag("check-server") {
        if print_json {
            println!("{}", local_build(CLI_BUILD_COMMIT));
        } else {
            println!("rua {}", CLI_VERSION.as_str());
        }
        return ExitCode::SUCCESS;
    }

    match check_server(server_url, CLI_BUILD_COMMIT, print_json).await {
        Ok((exit_code, output)) => {
            println!("{output}");
            exit_code
        }
        Err(failure) => {
            eprintln!("{}", failure.to_json());
            failure.exit_code()
        }
    }
}

fn local_build(commit: Option<&str>) -> serde_json::Value {
    json!({ "version": CLI_PACKAGE_VERSION, "commit": commit })
}

async fn check_server(
    server_url: &str,
    local_commit: Option<&str>,
    print_json: bool,
) -> Result<(ExitCode, String), Failure> {
    let server = fetch_server_version(server_url).await?;
    let comparison = match (local_commit, server.commit.as_deref()) {
        (Some(cli_commit), Some(server_commit)) if cli_commit == server_commit => "match",
        (Some(_), Some(_)) => "mismatch",
        _ => "unknown",
    };

    let output = if print_json {
        json!({ "cli": local_build(local_commit), "server": server, "comparison": comparison })
            .to_string()
    } else {
        format!(
            "CLI     {}\nServer  {} (commit {})\nSource commits: {comparison}",
            CLI_VERSION.as_str(),
            server.version,
            server.commit.as_deref().unwrap_or("unknown"),
        )
    };
    Ok((ExitCode::from(u8::from(comparison != "match")), output))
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

#[cfg(test)]
mod tests {
    use axum::{Json, Router, extract::Path, routing::get};

    use super::*;

    #[tokio::test]
    async fn server_check_reports_source_commit_outcomes() -> Result<(), Box<dyn std::error::Error>>
    {
        const LOCAL_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
        const OTHER_COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let app = Router::new().route(
            "/{build}/version",
            get(|Path(build): Path<String>| async move {
                Json(ServerVersion {
                    version: "1.2.3".into(),
                    commit: match build.as_str() {
                        "matching" => Some(LOCAL_COMMIT.into()),
                        "different" => Some(OTHER_COMMIT.into()),
                        _ => None,
                    },
                    binary_commit: None,
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        for (build, local_commit, server_commit, comparison, exit_code) in [
            (
                "matching",
                Some(LOCAL_COMMIT),
                Some(LOCAL_COMMIT),
                "match",
                0,
            ),
            (
                "different",
                Some(LOCAL_COMMIT),
                Some(OTHER_COMMIT),
                "mismatch",
                1,
            ),
            ("missing", Some(LOCAL_COMMIT), None, "unknown", 1),
            ("matching", None, Some(LOCAL_COMMIT), "unknown", 1),
        ] {
            let (actual_exit_code, output) =
                check_server(&format!("{origin}/{build}"), local_commit, true)
                    .await
                    .map_err(|failure| failure.to_json().to_string())?;
            assert_eq!(actual_exit_code, ExitCode::from(exit_code));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&output)?,
                json!({
                    "cli": { "version": CLI_PACKAGE_VERSION, "commit": local_commit },
                    "server": { "version": "1.2.3", "commit": server_commit, "binary_commit": null },
                    "comparison": comparison,
                }),
            );
        }

        let Err(failure) = check_server(&origin, Some(LOCAL_COMMIT), true).await else {
            return Err("expected HTTP 404 to fail the version check".into());
        };
        assert_eq!(failure.exit_code(), ExitCode::from(3));
        let error = failure.to_json();
        assert_eq!(error["error"]["kind"], "connection");
        assert!(
            error["error"]["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("404"))
        );
        server.abort();
        Ok(())
    }
}
