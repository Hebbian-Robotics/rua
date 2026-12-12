//! The owner CLI reads JSON without applying the compact motion-response formatter.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{FromArgMatches, Parser, Subcommand};
use hebbian_rua::configuration::{ConfigurationClient, Confirmations};
use hebbian_rua::contracts::{ConfigurationPlan, GroupConfiguration};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::output::{Failure, json_value};

#[derive(Parser)]
#[command(
    name = "configuration",
    about = "Inspect and manage one provisioned controller using RUA_MANAGEMENT_TOKEN"
)]
pub(super) struct Configuration {
    /// Exact controller name in the server setup.
    #[arg(long)]
    group: String,
    /// Management API path before /controllers, e.g. v1 or v1/fleet for a gateway.
    #[arg(long, default_value = "v1")]
    api_prefix: String,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Print the current portable configuration for editing.
    Show,
    /// Report the approved and applied revisions, live feedback and camera health.
    Status,
    /// Compare the latest runtime, approved configuration and verified baseline.
    Diff,
    /// Review an edit. Save stdout as the proposal for apply.
    Plan { configuration: PathBuf },
    /// Commit a reviewed proposal. Verify separately after the controller connects.
    Apply {
        plan: PathBuf,
        /// The physical arm membership, mounts and workspace clearance are correct.
        #[arg(long)]
        confirm_layout: bool,
        /// Camera roles and their physical bindings were checked.
        #[arg(long)]
        confirm_cameras: bool,
    },
    /// Record a verified baseline only after independent readiness checks.
    Verify {
        #[arg(long)]
        revision: u64,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    version: u8,
    origin: String,
    api_prefix: String,
    group: String,
    change: ConfigurationPlan,
}

fn read_file<T: DeserializeOwned>(path: &Path) -> Result<T, Failure> {
    let file = std::fs::File::open(path)
        .map_err(|error| Failure::Io(format!("{}: {error}", path.display())))?;
    serde_json::from_reader(file)
        .map_err(|error| Failure::Usage(format!("{}: {error}", path.display())))
}

pub(super) async fn run(matches: &clap::ArgMatches, server: &str) -> ExitCode {
    let configuration =
        Configuration::from_arg_matches(matches).unwrap_or_else(|error| error.exit());
    match execute(configuration, server).await {
        Ok(result) => {
            println!("{result}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{}", error.to_json());
            error.exit_code()
        }
    }
}

async fn execute(configuration: Configuration, server: &str) -> Result<Value, Failure> {
    let token = std::env::var("RUA_MANAGEMENT_TOKEN")
        .map_err(|_| Failure::Usage("Set RUA_MANAGEMENT_TOKEN for this server".into()))?;
    let origin = hebbian_rua::hosted::parse_origin(server)?.to_string();
    let group = configuration.group;
    let api_prefix = configuration.api_prefix;
    let segments = api_prefix.split('/').collect::<Vec<_>>();
    let client = ConfigurationClient::with_prefix(&origin, &segments, &group, &token)?;
    let client = match std::env::var("RUA_CONFIGURATION_OPERATOR_PROOF") {
        Ok(proof) => client.with_operator_proof(&proof)?,
        Err(std::env::VarError::NotPresent) => client,
        Err(_) => {
            return Err(Failure::Usage(
                "Invalid RUA_CONFIGURATION_OPERATOR_PROOF".into(),
            ));
        }
    };
    match configuration.action {
        Action::Show => json_value(&client.read().await?.configuration),
        Action::Status => json_value(&client.status().await?),
        Action::Diff => {
            let status = client.status().await?;
            let observed = status.runtime_bindings();
            let differences = status
                .desired
                .configuration
                .differences(status.desired.verified_configuration.as_ref(), &observed);
            Ok(serde_json::json!({
                "version":1,
                "revision":status.desired.revision,
                "applied_revision":status.applied_revision,
                "verified_revision":status.desired.verified_revision,
                "differences":differences,
                "issues":status.readiness_issues(),
            }))
        }
        Action::Plan { configuration } => {
            let target = read_file::<GroupConfiguration>(&configuration)?;
            let change = client.plan(target).await?;
            json_value(&Proposal {
                version: 1,
                origin,
                api_prefix,
                group,
                change,
            })
        }
        Action::Apply {
            plan,
            confirm_layout,
            confirm_cameras,
        } => {
            let proposal = read_file::<Proposal>(&plan)?;
            if proposal.version != 1
                || proposal.origin != origin
                || proposal.api_prefix != api_prefix
                || proposal.group != group
            {
                return Err(Failure::Usage(
                    "Plan version, server, API prefix or group does not match".into(),
                ));
            }
            let confirmations = Confirmations {
                layout: confirm_layout,
                cameras: confirm_cameras,
            };
            json_value(&client.apply(&proposal.change, confirmations, None).await?)
        }
        Action::Verify { revision } => json_value(&client.verify(revision, None).await?),
    }
}
