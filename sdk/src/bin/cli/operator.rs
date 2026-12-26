//! Operator commands for a server's camera registry and robot records.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{FromArgMatches, Parser, Subcommand};
use hebbian_rua::RuaApi;
use hebbian_rua::contracts::{RobotCorrection, RobotCorrectionRequest, RobotId};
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
    /// Inspect and change the controllers a server runs.
    #[command(subcommand)]
    Controllers(ControllerAction),
    /// Registered cameras: who publishes each one and which robots use it.
    #[command(subcommand)]
    Cameras(CameraAction),
    /// Recorded robots and corrections about which robots are the same setup.
    #[command(subcommand)]
    Robots(RobotAction),
}

#[derive(Subcommand)]
enum ControllerAction {
    /// Show desired revisions and observed runtime status.
    List,
    /// Read the current controller record.
    Show { controller_id: String },
    /// Create a controller or replace the specified revision from JSON.
    Apply {
        controller_id: String,
        #[arg(long)]
        expected_revision: Option<u64>,
        record: PathBuf,
    },
    /// Drain and retire the specified controller revision.
    Retire {
        controller_id: String,
        #[arg(long)]
        expected_revision: u64,
    },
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
    /// List robots sharing a board, a control group's USB controller or a camera with this robot.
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

fn read_record<Record: serde::de::DeserializeOwned>(path: &PathBuf) -> Result<Record, Failure> {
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

/// How an operator command authorizes.
#[derive(Debug, PartialEq, Eq)]
enum OperatorCredential {
    /// A self-hosted server's management token.
    ManagementToken(String),
    /// A sign-in that hosted RUA exchanges for its management token.
    SignIn(reqwest::Url),
}

// INVARIANT: The management token is sent only to an API with no saved
// sign-in, so a token exported for a self-hosted server never reaches hosted
// RUA. An account token in RUA_API_TOKEN never authorizes operator work.
fn choose_credential(
    signed_in: Option<reqwest::Url>,
    management_token: Option<String>,
) -> Result<OperatorCredential, Failure> {
    match (signed_in, management_token) {
        (Some(_), Some(_)) => Err(Failure::Usage(
            "This API uses your RUA sign-in. Unset RUA_MANAGEMENT_TOKEN, or choose the self-hosted server with --api-url".into(),
        )),
        (Some(origin), None) => Ok(OperatorCredential::SignIn(origin)),
        (None, Some(token)) => Ok(OperatorCredential::ManagementToken(token)),
        (None, None) => Err(Failure::Usage(
            "Set RUA_MANAGEMENT_TOKEN for this server, or sign in with rua auth login on hosted RUA".into(),
        )),
    }
}

pub(super) async fn run(matches: &clap::ArgMatches, api_url: &str) -> ExitCode {
    let operator = Operator::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    let result = async {
        let signed_in = crate::hosted_session::signed_in_api_origin(api_url).await?;
        let management_token = std::env::var("RUA_MANAGEMENT_TOKEN").ok();
        match choose_credential(signed_in, management_token)? {
            OperatorCredential::ManagementToken(token) => {
                execute(&RuaApi::open(api_url, Some(&token))?, operator.area).await
            }
            OperatorCredential::SignIn(origin) => {
                crate::target::with_signed_in_api(origin, api_url, async |api| {
                    execute(api, operator.area).await
                })
                .await
            }
        }
    }
    .await;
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
        Area::Controllers(ControllerAction::List) => json_value(&api.list_controllers().await?),
        Area::Controllers(ControllerAction::Show { controller_id }) => {
            json_value(&api.get_controller(&controller_id).await?)
        }
        Area::Controllers(ControllerAction::Apply {
            controller_id,
            expected_revision,
            record,
        }) => json_value(
            &api.apply_controller(&controller_id, expected_revision, &read_record(&record)?)
                .await?,
        ),
        Area::Controllers(ControllerAction::Retire {
            controller_id,
            expected_revision,
        }) => json_value(
            &api.retire_controller(&controller_id, expected_revision)
                .await?,
        ),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hosted() -> reqwest::Url {
        reqwest::Url::parse("https://api.example.test").expect("valid origin")
    }

    #[test]
    fn the_management_token_never_goes_to_a_signed_in_api() {
        assert!(choose_credential(Some(hosted()), Some("secret".into())).is_err());
        assert_eq!(
            choose_credential(Some(hosted()), None).ok(),
            Some(OperatorCredential::SignIn(hosted()))
        );
        assert_eq!(
            choose_credential(None, Some("secret".into())).ok(),
            Some(OperatorCredential::ManagementToken("secret".into()))
        );
        assert!(choose_credential(None, None).is_err());
    }
}
