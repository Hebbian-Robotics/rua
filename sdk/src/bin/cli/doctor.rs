//! Read-only checks for the selected server and hosted account.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use hebbian_rua::Error;
use serde_json::{Value, json};

use super::{hosted_session, version};

pub(super) fn command() -> Command {
    Command::new("doctor")
        .about("Report server connectivity and optional hosted account access as JSON")
        .arg(
            Arg::new("api-url")
                .long("api-url")
                .env("RUA_API_URL")
                .value_name("URL")
                .help("Check credentials and arm assignments for this hosted API origin"),
        )
}

pub(super) async fn run(arguments: &ArgMatches, server_url: &str) -> ExitCode {
    let api_url = arguments.get_one::<String>("api-url").map(String::as_str);
    let (server, (account, arms, hosted_ok)) = tokio::join!(
        version::fetch_server_version(server_url),
        hosted_checks(api_url),
    );
    let server_ok = server.is_ok();
    let server = match server {
        Ok(version) => json!({ "status": "ok", "version": version }),
        Err(Error::Http { status, .. }) => {
            json!({ "status": "http_error", "http_status": status })
        }
        Err(error) => json!({ "status": "error", "detail": error.to_string() }),
    };
    println!(
        "{}",
        json!({
            "server_url": display_url(server_url),
            "api_url": api_url.and_then(display_url),
            "server": server,
            "account": account,
            "arms": arms,
        })
    );
    ExitCode::from(u8::from(!(server_ok && hosted_ok)))
}

fn display_url(value: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(value).ok()?;
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

async fn hosted_checks(api_url: Option<&str>) -> (Value, Value, bool) {
    let skipped = || json!({ "status": "skipped" });
    let Some(api_url) = api_url else {
        return (skipped(), skipped(), true);
    };
    let (origin, bearer) = match hosted_session::resolve_account(Some(api_url)).await {
        Ok(credentials) => credentials,
        Err(error) => {
            return (
                json!({ "status": "error", "detail": error.to_string() }),
                skipped(),
                false,
            );
        }
    };
    match async {
        super::hosted::directory_client(&origin, Some(&bearer))?
            .list_arm_assignments()
            .await
    }
    .await
    {
        Ok(arms) => (
            json!({ "status": "authenticated" }),
            json!({ "status": "ok", "assigned": arms.arms }),
            true,
        ),
        Err(Error::Http { status: 401, .. }) => (
            json!({ "status": "rejected", "http_status": 401 }),
            skipped(),
            false,
        ),
        Err(error) => (
            json!({ "status": "credential_available" }),
            json!({ "status": "error", "detail": error.to_string() }),
            false,
        ),
    }
}
