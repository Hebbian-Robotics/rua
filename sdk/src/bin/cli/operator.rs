//! Operator commands for a server's camera registry and robot records.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{FromArgMatches, Parser, Subcommand};
use hebbian_rua::RuaApi;
use hebbian_rua::contracts::{CameraRecord, RobotCorrection, RobotCorrectionRequest, RobotId};
use serde_json::Value;

use crate::output::{Failure, json_value};

#[derive(Parser)]
#[command(
    name = "operator",
    about = "Manage registered cameras and robot records with RUA_MANAGEMENT_TOKEN, or an operator sign-in on hosted RUA"
)]
pub(super) struct Operator {
    #[command(subcommand)]
    area: Area,
}

#[derive(Subcommand)]
enum Area {
    /// Registered cameras: who publishes each one and which robots use it.
    #[command(subcommand)]
    Cameras(CameraAction),
    /// Recorded robots and corrections about which robots are the same setup.
    #[command(subcommand)]
    Robots(RobotAction),
}

#[derive(Subcommand)]
enum CameraAction {
    /// Print every registered camera at its current revision.
    List,
    /// Print one camera, or one saved revision of it.
    Show {
        camera_id: String,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Register a camera from a JSON record file, or - for stdin.
    Create { record: PathBuf },
    /// Replace a camera that is still at the revision you reviewed.
    Update {
        camera_id: String,
        #[arg(long)]
        expected_revision: u64,
        record: PathBuf,
    },
}

#[derive(Subcommand)]
enum RobotAction {
    /// List robots sharing a board, an arm's USB controller or a camera with this robot.
    Related {
        robot_id: String,
        /// Ignore corrections and relate robots by shared parts only.
        #[arg(long)]
        raw: bool,
    },
    /// Print every correction in the order recorded.
    Corrections,
    /// Record that two robots are, or are not, the same setup.
    Correct {
        #[arg(value_parser = robot_id)]
        first: RobotId,
        #[arg(value_parser = robot_id)]
        second: RobotId,
        /// The robots are the same setup.
        #[arg(
            long,
            conflicts_with = "different",
            required_unless_present = "different"
        )]
        same: bool,
        /// The robots are different setups.
        #[arg(long)]
        different: bool,
        /// Who is making the correction. Hosted RUA records the signed-in operator.
        #[arg(long, env = "USER")]
        author: String,
        #[arg(long)]
        reason: String,
    },
}

fn robot_id(raw: &str) -> Result<RobotId, String> {
    RobotId::try_from(raw.to_owned())
}

fn read_record(path: &PathBuf) -> Result<CameraRecord, Failure> {
    let bytes = if path.as_os_str() == "-" {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes)
            .map_err(|error| Failure::Io(format!("stdin: {error}")))?;
        bytes
    } else {
        std::fs::read(path).map_err(|error| Failure::Io(format!("{}: {error}", path.display())))?
    };
    serde_json::from_slice(&bytes)
        .map_err(|error| Failure::Usage(format!("{}: {error}", path.display())))
}

pub(super) fn command() -> clap::Command {
    <Operator as clap::CommandFactory>::command()
}

pub(super) async fn run(matches: &clap::ArgMatches, api_url: &str) -> ExitCode {
    let operator = Operator::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    let result = match std::env::var("RUA_MANAGEMENT_TOKEN") {
        // WHY: A self-hosted server authorizes operators by its management
        // token; hosted RUA exchanges an operator's sign-in for it.
        Ok(token) => match RuaApi::open(api_url, Some(&token)) {
            Ok(api) => execute(&api, operator.area).await,
            Err(error) => Err(error.into()),
        },
        Err(_) => {
            crate::target::with_api(api_url, async |api| execute(api, operator.area).await).await
        }
    };
    match result {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(failure) => {
            eprintln!("{}", failure.to_json());
            failure.exit_code()
        }
    }
}

async fn execute(api: &RuaApi, area: Area) -> Result<Value, Failure> {
    match area {
        Area::Cameras(CameraAction::List) => json_value(&api.list_registered_cameras().await?),
        Area::Cameras(CameraAction::Show {
            camera_id,
            revision: None,
        }) => json_value(&api.get_registered_camera(&camera_id).await?),
        Area::Cameras(CameraAction::Show {
            camera_id,
            revision: Some(revision),
        }) => json_value(
            &api.get_registered_camera_revision(&camera_id, &revision.to_string())
                .await?,
        ),
        Area::Cameras(CameraAction::Create { record }) => {
            json_value(&api.create_registered_camera(&read_record(&record)?).await?)
        }
        Area::Cameras(CameraAction::Update {
            camera_id,
            expected_revision,
            record,
        }) => json_value(
            &api.replace_registered_camera(&camera_id, expected_revision, &read_record(&record)?)
                .await?,
        ),
        Area::Robots(RobotAction::Related { robot_id, raw }) => json_value(
            &api.list_related_robots(&robot_id, raw.then_some("true"))
                .await?,
        ),
        Area::Robots(RobotAction::Corrections) => json_value(&api.list_robot_corrections().await?),
        Area::Robots(RobotAction::Correct {
            first,
            second,
            same,
            different: _,
            author,
            reason,
        }) => {
            let robots = [first, second];
            let correction = if same {
                RobotCorrection::SameSetup { robots }
            } else {
                RobotCorrection::DifferentSetup { robots }
            };
            json_value(
                &api.record_robot_correction(&RobotCorrectionRequest {
                    correction,
                    author,
                    reason,
                })
                .await?,
            )
        }
    }
}
