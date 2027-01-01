use crate::output::{Failure, json_value, print_result};
use crate::robots::list_robots;
use crate::target::Target;
use crate::workspaces::resolve_workspace;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use hebbian_rua::contracts::SetRobotAliasRequest;
use std::ffi::OsString;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "control-groups",
    bin_name = "rua control-groups",
    about = "Discover robots and the control groups assigned to your workspaces"
)]
struct ControlGroups {
    #[command(subcommand)]
    command: ControlGroupsCommand,
}

#[derive(Subcommand)]
enum ControlGroupsCommand {
    /// List the robots you can use, with your aliases.
    Robots {
        /// Only robots in this workspace, by name or ID.
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
    /// Set your personal alias for a robot.
    Alias {
        /// The robot's ID, current alias or location.
        #[arg(long)]
        robot: String,
        alias: String,
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
    /// List your workspaces' control groups and the robots that serve them.
    List {
        /// Only this workspace, by name or ID.
        #[arg(long)]
        workspace: Option<String>,
        /// The RUA API origin.
        #[arg(long, env = "RUA_API_URL")]
        api_url: Option<String>,
    },
}

pub(super) async fn run(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let parsed = ControlGroups::command()
        .no_binary_name(true)
        .get_matches_from(arguments);
    run_matches(&parsed).await
}

pub(super) async fn run_matches(parsed: &clap::ArgMatches) -> ExitCode {
    let arguments = ControlGroups::from_arg_matches(parsed).unwrap_or_else(|error| error.exit());
    let result: Result<_, Failure> = async {
        let api_url = match &arguments.command {
            ControlGroupsCommand::List { api_url, .. }
            | ControlGroupsCommand::Robots { api_url, .. }
            | ControlGroupsCommand::Alias { api_url, .. } => api_url.as_deref(),
        };
        let target = Target::resolve(api_url, None).await?;
        crate::target::with_api(&target.api_url, async |api| match arguments.command {
            ControlGroupsCommand::Robots { workspace, .. } => list_robots(api, workspace).await,
            ControlGroupsCommand::Alias { robot, alias, .. } => {
                let robot = crate::target::find_robot(api, Some(&robot)).await?;
                json_value(
                    &api.set_robot_alias(&robot.id, &SetRobotAliasRequest { alias })
                        .await?,
                )
            }
            ControlGroupsCommand::List { workspace, .. } => {
                let control_groups = match workspace {
                    Some(workspace) => {
                        let workspace_id = resolve_workspace(api, &workspace).await?.to_string();
                        api.list_workspace_control_groups(&workspace_id)
                            .await?
                            .control_groups
                    }
                    None => api.list_workspace_assignments().await?.control_groups,
                };
                json_value(&control_groups)
            }
        })
        .await
    }
    .await;
    print_result(result)
}
pub(super) fn command() -> clap::Command {
    ControlGroups::command()
}
