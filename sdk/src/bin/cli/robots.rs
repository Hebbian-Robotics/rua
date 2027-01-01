use crate::output::{Failure, json_value, print_result};
use crate::target::Target;
use crate::workspaces::resolve_workspace;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use hebbian_rua::RuaApi;
use serde_json::{Value, json};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "robot", about = "Manage robots in your workspaces")]
struct Robots {
    #[command(subcommand)]
    command: RobotCommand,
}

#[derive(Subcommand)]
enum RobotCommand {
    /// List the robots you can use, with your aliases.
    List {
        /// Only robots in this workspace, by name or ID.
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Register a robot and save its controller connection on this computer.
    #[cfg(unix)]
    Add(crate::enrollment::AddRobot),
}

pub(super) fn robot_command() -> clap::Command {
    Robots::command()
}

pub(super) async fn run_robot(matches: &clap::ArgMatches, target: &Target) -> ExitCode {
    let arguments = Robots::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    print_result(match arguments.command {
        RobotCommand::List { workspace } => {
            crate::target::with_api(&target.api_url, async |api| {
                list_robots(api, workspace).await
            })
            .await
        }
        #[cfg(unix)]
        RobotCommand::Add(arguments) => arguments.enroll(&target.api_url).await,
    })
}

pub(super) async fn list_robots(api: &RuaApi, workspace: Option<String>) -> Result<Value, Failure> {
    let mut robots = api.list_robots().await?;
    if let Some(workspace) = workspace {
        let workspace = resolve_workspace(api, &workspace).await?.to_string();
        robots.retain(|robot| robot.workspace_id == workspace);
    }
    json_value(&robots)
}

/// Choose the robot later commands use, or show the current choice.
#[derive(Parser)]
#[command(
    name = "select",
    about = "Choose the robot later commands use on this API",
    long_about = "Choose the robot later commands use on this API. `rua select ROBOT` saves the robot's ID \
for the API. `rua select` shows the choice and the robots you can use. --robot and RUA_ROBOT override it."
)]
struct SelectRobot {
    /// The robot's ID, your alias for it, or its location.
    selection: Option<String>,
    /// Forget the saved robot.
    #[arg(long, conflicts_with = "selection")]
    clear: bool,
}

pub(super) fn select_command() -> clap::Command {
    SelectRobot::command()
}

/// `rua select --clear`, which runs before the saved choice is read.
pub(super) fn clear_selection() -> ExitCode {
    print_result(
        crate::target::clear()
            .map(|()| json!({ "robot": null }))
            .map_err(Failure::from),
    )
}

pub(super) async fn run_select(matches: &clap::ArgMatches, target: &Target) -> ExitCode {
    let arguments = SelectRobot::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    let result: Result<Value, Failure> = async {
        crate::target::with_api(&target.api_url, async |api| {
            let Some(selection) = arguments.selection.as_deref() else {
                return Ok(json!({
                    "api_url": target.api_url,
                    "robot": target.robot,
                    "available": api.list_robots().await?,
                }));
            };
            let robot = crate::target::find_robot(api, Some(selection)).await?;
            crate::target::save(&target.api_url, &robot.id)?;
            Ok(json!({ "api_url": target.api_url, "robot": robot }))
        })
        .await
    }
    .await;
    print_result(result)
}
