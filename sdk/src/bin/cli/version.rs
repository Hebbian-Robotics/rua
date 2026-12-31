//! Local build metadata and comparison with a RUA server's version endpoint.

use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use hebbian_rua::Error;
use hebbian_rua::contracts::ServerVersion;
use serde_json::json;

use super::commands::{CLI_BUILD_COMMIT, CLI_PACKAGE_VERSION, CLI_VERSION};
use super::output::Failure;

#[derive(Clone, Copy)]
enum ServerVersionMode {
    ServerOnly,
    Compare { local_commit: Option<&'static str> },
}

pub(super) fn command() -> Command {
    Command::new("version")
        .about("Print or compare CLI and server build versions")
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print machine-readable build metadata"),
        )
        .arg(
            Arg::new("server-only")
                .long("server-only")
                .action(ArgAction::SetTrue)
                .conflicts_with("check-server")
                .help("Print build metadata for the server selected by --api-url"),
        )
        .arg(
            Arg::new("check-server")
                .long("check-server")
                .action(ArgAction::SetTrue)
                .help("Compare source commits with the server selected by --api-url"),
        )
}

pub(super) fn needs_server(arguments: &ArgMatches) -> bool {
    arguments.get_flag("check-server") || arguments.get_flag("server-only")
}

pub(super) fn run_local(arguments: &ArgMatches) -> ExitCode {
    if arguments.get_flag("json") {
        println!("{}", local_build(CLI_BUILD_COMMIT));
    } else {
        println!("rua {}", CLI_VERSION.as_str());
    }
    ExitCode::SUCCESS
}

pub(super) async fn run(arguments: &ArgMatches, server_url: &str) -> ExitCode {
    let print_json = arguments.get_flag("json");
    let mode = if arguments.get_flag("check-server") {
        ServerVersionMode::Compare {
            local_commit: CLI_BUILD_COMMIT,
        }
    } else if arguments.get_flag("server-only") {
        ServerVersionMode::ServerOnly
    } else {
        return run_local(arguments);
    };

    match server_version_output(server_url, mode, print_json).await {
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

async fn server_version_output(
    server_url: &str,
    mode: ServerVersionMode,
    print_json: bool,
) -> Result<(ExitCode, String), Failure> {
    let server = fetch_server_version(server_url)
        .await
        .map_err(|error| match error {
            Error::Http { status, .. } => Error::Connection(format!("HTTP {status} from /version")),
            other @ (Error::Connection(_)
            | Error::Refused { .. }
            | Error::Incomplete { .. }
            | Error::Timeout(_)
            | Error::CameraUnavailable { .. }
            | Error::RobotSelection(_)
            | Error::FrameTooLarge(_)) => other,
        })?;
    let server_build = || {
        format!(
            "Server  {} (commit {})",
            server.version,
            server.commit.as_deref().unwrap_or("unknown"),
        )
    };
    let ServerVersionMode::Compare { local_commit } = mode else {
        let output = if print_json {
            json!(server).to_string()
        } else {
            server_build()
        };
        return Ok((ExitCode::SUCCESS, output));
    };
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
            "CLI     {}\n{}\nSource commits: {comparison}",
            CLI_VERSION.as_str(),
            server_build(),
        )
    };
    Ok((ExitCode::from(u8::from(comparison != "match")), output))
}

pub(super) async fn fetch_server_version(api_url: &str) -> Result<ServerVersion, Error> {
    super::target::with_api(api_url, async |api| {
        tokio::time::timeout(Duration::from_secs(5), api.get_server_version())
            .await
            .map_err(|_| Error::Timeout("server version"))?
    })
    .await
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, extract::Path, routing::get};

    use super::*;

    #[tokio::test]
    async fn server_version_modes_report_metadata_and_source_commit_outcomes()
    -> Result<(), Box<dyn std::error::Error>> {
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
            let (actual_exit_code, output) = server_version_output(
                &format!("{origin}/{build}"),
                ServerVersionMode::Compare { local_commit },
                true,
            )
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

        let (exit_code, output) = server_version_output(
            &format!("{origin}/missing"),
            ServerVersionMode::ServerOnly,
            true,
        )
        .await
        .map_err(|failure| failure.to_json().to_string())?;
        assert_eq!(exit_code, ExitCode::SUCCESS);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output)?,
            json!({ "version": "1.2.3", "commit": null, "binary_commit": null }),
        );

        for mode in [
            ServerVersionMode::ServerOnly,
            ServerVersionMode::Compare {
                local_commit: Some(LOCAL_COMMIT),
            },
        ] {
            let Err(failure) = server_version_output(&origin, mode, true).await else {
                return Err("expected HTTP 404 to fail the version request".into());
            };
            assert_eq!(failure.exit_code(), ExitCode::from(3));
            let error = failure.to_json();
            assert_eq!(error["error"]["kind"], "connection");
            assert!(
                error["error"]["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("404")),
                "{error}"
            );
        }
        server.abort();
        Ok(())
    }
}
