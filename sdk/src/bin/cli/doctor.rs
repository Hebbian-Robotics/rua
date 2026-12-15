//! Read-only checks for the selected API and robot.

use std::process::ExitCode;

use clap::{ArgMatches, Command};
use hebbian_rua::{Error, RobotSelector};
use serde_json::{Value, json};

use super::target::{self, Target};
use super::version;

pub(super) fn command() -> Command {
    Command::new("doctor")
        .about("Report API connectivity, credentials and the selected robot as JSON")
}

pub(super) async fn run(_arguments: &ArgMatches, selection: &Target) -> ExitCode {
    let (server, (robots, robots_ok)) = tokio::join!(
        version::fetch_server_version(&selection.api_url),
        robot_checks(selection),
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
            "api_url": display_url(&selection.api_url),
            "server": server,
            "robots": robots,
        })
    );
    ExitCode::from(u8::from(!(server_ok && robots_ok)))
}

fn display_url(value: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(value).ok()?;
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

async fn robot_checks(selection: &Target) -> (Value, bool) {
    let listed = target::with_api(&selection.api_url, async |api| api.list_robots().await).await;
    match listed {
        Ok(robots) => {
            let selector = RobotSelector::parse(selection.robot.as_deref());
            let (selected, selected_ok) = match (selector.select(&robots), &selection.robot) {
                (Ok(robot), _) => (json!({ "status": "ok", "id": robot.id }), true),
                // WHY: Several robots and no choice is a normal setup, not a fault:
                // each command then names its robot.
                (Err(error), None) => (
                    json!({ "status": "unselected", "detail": error.to_string() }),
                    true,
                ),
                (Err(error), Some(_)) => (
                    json!({ "status": "error", "detail": error.to_string() }),
                    false,
                ),
            };
            (
                json!({ "status": "ok", "available": robots, "selected": selected }),
                selected_ok,
            )
        }
        Err(Error::Http { status: 401, .. }) => {
            (json!({ "status": "rejected", "http_status": 401 }), false)
        }
        Err(error) => (
            json!({ "status": "error", "detail": error.to_string() }),
            false,
        ),
    }
}
