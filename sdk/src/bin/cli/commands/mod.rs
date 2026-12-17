//! The command line: what each command takes, and how its arguments become
//! contract types. `--help` is the agent's manual, so it carries units and examples.
#![allow(
    clippy::doc_markdown,
    reason = "CLI help text is prose for agents, not item documentation."
)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use hebbian_rua::contracts::ClientName;

/// A minimal `Job`, shown in `job run --help`; a unit test parses it so the
/// help cannot drift from the contract.
macro_rules! job_request_example {
    () => {
        r#"{"steps": [{"arms": {"arm": {"goal": {"joints_degrees": [0, -30, 30, 0, 0]}, "gripper_opening": 1.0}}}, {"arms": {"arm": {"gripper_opening": 0.0}}}]}"#
    };
}

const ABOUT: &str = "Commands print one JSON value on stdout and exit. The phone-invite command prints its URL
as plain text unless you pass --raw.

Motion flags name their units. Use millimetres for world positions (+X forward, +Y left,
+Z up) and degrees for joint angles and jaw yaw. Gripper opening is 0 (closed) to 1 (open).
Motion JSON uses the SDK's model fields (position_mm, joints_degrees,
max_joint_speed_degrees_per_second). Use --input-native for native RUA server JSON.
Output is the same concise model view the SDKs give their tools: positions in millimetres
(`position_mm`), joint angles in degrees (`joints_degrees`), rounded, null fields omitted, and
history and diagnostics left out (checkpoints, trace metadata, render geometry, a sequence's full
steps, each arm's last command). `state` also keeps the robot `description` (frames). Pass `--raw` for full records with the server's native field units.
Motion commands wait for the outcome and exit 1 unless it completed.

Run `rua connect` before enabling an arm or running a job, and `rua disconnect` when finished.
Motion commands submit jobs. The server reserves the arms until the run ends.

Exit codes: 0 completed, 1 refused or not completed (stopped, faulted, limited...), 2 usage,
3 connection failure or timeout.
Failures print {\"error\": {\"kind\", \"detail\", ...}} as JSON on stderr.";

pub(super) const CLI_BUILD_COMMIT: Option<&str> = option_env!("RUA_BUILD_COMMIT");
pub(super) const CLI_PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub(super) static CLI_VERSION: LazyLock<String> = LazyLock::new(|| match CLI_BUILD_COMMIT {
    Some(commit) => format!("{CLI_PACKAGE_VERSION} (commit {commit})"),
    None => format!("{CLI_PACKAGE_VERSION} (local build)"),
});

#[derive(Debug, Parser)]
#[command(name = "rua", bin_name = "rua", version = CLI_VERSION.as_str(), about = "Connect to a running RUA server", long_about = ABOUT)]
pub struct Cli {
    /// The RUA API URL. Defaults to the API saved by `rua select`, else the local
    /// server at http://127.0.0.1:8792.
    #[arg(
        long,
        global = true,
        alias = "server",
        env = "RUA_API_URL",
        value_name = "URL"
    )]
    pub api_url: Option<String>,
    /// The robot's ID, your alias for it, or its location. Defaults to the robot
    /// saved by `rua select`, else the API's only robot.
    #[arg(long, global = true, env = "RUA_ROBOT")]
    pub robot: Option<String>,
    /// Print the server's full records in their native units instead of the compact
    /// millimetre and degree form.
    #[arg(long, global = true)]
    pub raw: bool,
    /// Refuse a power or motion command as stale once an arm's revision has moved on, so
    /// nothing acts on an interrupted view (an interlock raised since you read `state`).
    /// `ARM=REVISION` from state's `revision`; repeatable. Not applied to `stop`.
    #[arg(long, global = true, value_name = "ARM=REVISION", value_parser = parse_expected_revision)]
    pub expected_revision: Vec<(String, u64)>,
    /// Use a separate connection with this name, instead of the one everyone on this
    /// computer shares. Pass it to `rua connect` first.
    #[arg(long, global = true, env = "RUA_CONNECTION", value_name = "NAME", value_parser = parse_client_name)]
    pub connection: Option<ClientName>,
    #[command(subcommand)]
    pub command: Command,
}

pub(crate) fn duplicate_expected_revision(values: &[(String, u64)]) -> Option<&str> {
    let mut seen = HashSet::new();
    values
        .iter()
        .find_map(|(arm, _)| (!seen.insert(arm.as_str())).then_some(arm.as_str()))
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Report optional features configured on the selected server or controller.
    Capabilities,
    /// Print one state snapshot: arms, measured joints, tool pose, faults, interlocks.
    ///
    /// Example: rua state
    State,
    /// Describe the robot, its arms and coordinate frames.
    Describe,
    /// Capture selected arms and camera frames while checking arm revisions.
    /// Camera timestamps may differ; repeat --camera or --optional-camera.
    Observation {
        #[arg(long)]
        arm: Vec<String>,
        #[arg(long)]
        camera: Vec<String>,
        #[arg(long)]
        optional_camera: Vec<String>,
        /// Directory for captured JPEG files.
        #[arg(long, default_value = "observation")]
        output: PathBuf,
    },
    /// Connect this computer to the robot, starting a session if none is active.
    ///
    /// Every shell and agent on this computer shares the connection, and a background
    /// process keeps it up until `rua disconnect`. Sessions are recorded by default.
    /// Enabling arms and running jobs need a connection. Reads, stop and disable never do.
    ///
    /// Example: rua connect
    Connect(ConnectArgs),
    /// Disconnect this computer. The session ends when the last client disconnects.
    /// A running job finishes first, and arms keep their power.
    ///
    /// Example: rua disconnect
    Disconnect {
        /// Disconnect every client and end the session.
        #[arg(long)]
        all: bool,
    },
    /// Show who is connected, or look back at earlier sessions.
    #[command(subcommand)]
    Session(SessionCommand),
    /// Preflight, then enable the arm holding its current pose.
    ///
    /// Example: rua enable arm
    Enable { arm: String },
    /// Approve recovery after inspecting and supporting the arm, once it has faulted or been
    /// disabled and the server is waiting for approval (`recovery_issue` in state).
    ///
    /// Example: rua approve-recovery arm
    ApproveRecovery { arm: String },
    /// Stop, return to the rest pose, then turn torque off. If the arm cannot get
    /// there, it stays powered and the command fails.
    ///
    /// Example: rua disable arm
    Disable {
        arm: String,
        /// WARNING: turn torque off where the arm is. An unsupported arm falls.
        #[arg(long)]
        immediately: bool,
    },
    /// Stop the active motion and hold. Always accepted.
    ///
    /// Example: rua stop arm
    Stop { arm: String },
    /// Acknowledge a fault after inspecting the arm.
    ///
    /// Example: rua clear-fault arm
    ClearFault { arm: String },
    /// Preview independent pose candidates for one arm without moving it.
    ///
    /// Read a JSON object from a file or stdin. Use millimeters and degrees by
    /// default, or pass --input-native for meters and radians.
    ///
    /// Example: echo '{"arm":"arm","poses":[{"pose":{"position_mm":[200,0,100]}}]}' | rua preview-pose -
    PreviewPose {
        #[command(flatten)]
        input: MotionFileArgs,
    },
    /// Run a job across one or more arms, cancel a run, or inspect it.
    #[command(subcommand)]
    Job(JobCommand),
    /// Print an invite URL that streams a phone as camera `phone_<label>`.
    ///
    /// Example: rua phone-invite table_left
    PhoneInvite {
        /// Where the phone is placed: lowercase letters, digits and underscores.
        label: String,
    },
    /// List the cameras, or save a JPEG frame.
    ///
    /// Use `rua camera list` to get the camera names on the connected server.
    /// To discover USB devices on the server host, run `hebbian-rua-server camera devices`.
    ///
    /// For setup, live video and local previews, see
    /// https://github.com/Hebbian-Robotics/rua/blob/main/docs/cameras.md
    #[command(subcommand)]
    Camera(CameraCommand),

    /// Inspect operations, compilations, recordings and controller traces.
    #[command(subcommand)]
    Debug(DebugCommand),
}

#[derive(Debug, Args)]
pub struct ConnectArgs {
    /// Start the session without a recording. An active session keeps its choice.
    #[arg(long)]
    pub no_record: bool,
    /// Stay in this terminal and disconnect when interrupted.
    #[arg(long)]
    pub foreground: bool,
}

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// Print the active or most recent session and its clients.
    Status,
    /// List sessions, newest first.
    ///
    /// Example: rua session list --last 7d
    List {
        /// Only sessions open within this time: a number of m, h or d.
        #[arg(long, value_parser = parse_age)]
        last: Option<Duration>,
    },
}

fn parse_client_name(text: &str) -> Result<ClientName, String> {
    ClientName::try_from(text.to_owned())
}

fn parse_age(text: &str) -> Result<Duration, String> {
    let expected = || "expected a number of m, h or d, such as 24h".to_owned();
    let (amount, seconds) = [("m", 60), ("h", 3_600), ("d", 86_400)]
        .into_iter()
        .find_map(|(unit, seconds)| Some((text.strip_suffix(unit)?, seconds)))
        .ok_or_else(expected)?;
    amount
        .parse::<u32>()
        .map(|amount| Duration::from_secs(u64::from(amount) * seconds))
        .map_err(|_| expected())
}

#[derive(Debug, Subcommand)]
pub enum DebugCommand {
    /// Inspect the retained status of an operation by ID.
    Operation { id: String },
    /// Compile, inspect, import or run a retained job.
    #[command(subcommand)]
    Compilation(CompilationCommand),
    /// Print the recorder's state, with the recording name when available.
    Recording,
    /// The controller's per-cycle traces.
    #[command(subcommand)]
    Traces(TracesCommand),
}

/// A motion request in model units or an explicitly selected native RUA payload.
#[derive(Debug, Args)]
pub struct MotionFileArgs {
    /// A JSON file, or `-` for stdin.
    pub path: PathBuf,
    /// Read JSON in the native RUA schema, using the units specified by each field.
    #[arg(long)]
    pub input_native: bool,
}

/// `ARM=REVISION`, a revision read from `state`.
fn parse_expected_revision(text: &str) -> Result<(String, u64), String> {
    let (arm, revision) = text
        .split_once('=')
        .ok_or_else(|| "expected ARM=REVISION, such as arm=3".to_owned())?;
    let arm = arm.trim();
    if arm.is_empty() {
        return Err("expected ARM=REVISION with a non-empty arm name, such as arm=3".to_owned());
    }
    let revision = revision
        .trim()
        .parse::<u64>()
        .map_err(|error| format!("revision {revision:?}: {error}"))?;
    Ok((arm.to_owned(), revision))
}

#[derive(Debug, clap::Args)]
pub struct JobSubmissionArgs {
    /// Return the accepted job ID without waiting for completion.
    #[arg(long)]
    pub no_wait: bool,
}

#[derive(Debug, Subcommand)]
pub enum JobCommand {
    /// Run a job in SDK model units from a file or `-` for stdin and wait for it to
    /// end; exits 1 unless it completed.
    ///
    /// Example: rua job run steps.json --purpose "Move to the inspection pose"
    #[command(after_long_help = concat!(
        "A request (steps run in order; arms within a step start together and settle before \
         the next step; goal and gripper targets on an arm start together):\n",
        job_request_example!(),
        "\nA pose goal is {\"position_mm\": [x, y, z], \"orientation\": ...}, \
         where orientation is {\"quaternion\": [x, y, z, w]} or \
         {\"approach\": [x, y, z], \"jaw_yaw_degrees\": d}.\n         Use {\"kind\": \"rehome\"} as an arm's action to return it to its saved rest state.\n\
         For a timed single-arm move, set at_seconds beside each waypoint's at and the \
         step's goal. Times are in seconds from the start of the step and must increase."
    ))]
    Run {
        /// Job JSON, or - for stdin.
        #[arg(
            required_unless_present = "interactive",
            conflicts_with = "interactive"
        )]
        path: Option<PathBuf>,
        #[arg(long, conflicts_with = "interactive")]
        input_native: bool,
        /// Read newline-delimited tool poses in metres, hold or finish from stdin.
        #[arg(long,requires="arm",conflicts_with_all=["camera","no_wait","purpose"])]
        interactive: bool,
        #[arg(long, requires = "interactive")]
        arm: Option<String>,
        /// Cancel this specific run on the arm before starting interactive control.
        #[arg(long, requires = "interactive", value_name = "RUN_ID")]
        takeover: Option<String>,
        /// Sample this camera during the job; repeat for multiple cameras.
        #[arg(long)]
        camera: Vec<String>,
        /// A short description of what this job should accomplish.
        #[arg(long, required_unless_present = "interactive")]
        purpose: Option<String>,
        #[command(flatten)]
        submission: JobSubmissionArgs,
    },
    /// Cancel a job run by ID and print its final record.
    ///
    /// Example: rua job cancel <run-id>
    Cancel { id: String },
    /// Print a job run by ID.
    ///
    /// Example: rua job inspect <run-id>
    Inspect { id: String },
    /// Print the durable execution trace, including its recording references.
    Trace { id: String },
    /// Save retained job images and print their timing and retention metadata.
    /// Returns null if capture is pending or history is unavailable.
    Images {
        id: String,
        /// Directory for JPEG files.
        #[arg(long, default_value = "job-images")]
        output: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum CompilationCommand {
    /// Compile a job without moving the robot.
    Compile {
        #[command(flatten)]
        input: MotionFileArgs,
    },
    /// Print a portable, native-unit compilation artifact.
    Inspect { id: String },
    /// Import a native-unit artifact, recompiling its source for this server.
    Import { path: PathBuf },
    /// Run a retained compilation and wait for its outcome.
    Run {
        id: String,
        /// Link this new run to a finished execution.
        #[arg(long)]
        prior_job_run: Option<String>,
        /// A short description of what this job should accomplish.
        #[arg(long)]
        purpose: String,
        #[command(flatten)]
        submission: JobSubmissionArgs,
    },
}

#[derive(Debug, Subcommand)]
pub enum CameraCommand {
    /// List the cameras the media service knows, as a JSON array of {name, available}.
    ///
    /// Example: rua camera list
    List,
    /// Save the newest JPEG frame of a camera to a file and print its path.
    ///
    /// Example: rua camera snapshot wrist --out wrist.jpg
    Snapshot {
        name: String,
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum TracesCommand {
    /// List the trace files, newest first.
    ///
    /// Example: rua debug traces list
    List,
    /// Download traces into a directory exactly as served, still gzip-compressed (`gunzip` them);
    /// every trace unless IDs from `traces list` are given. Prints the paths written.
    ///
    /// Example: rua debug traces pull --output traces
    Pull {
        trace_ids: Vec<String>,
        #[arg(long, default_value = "traces")]
        output: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("hebbian-rua").chain(arguments.iter().copied()))
    }

    #[test]
    fn job_accepts_robot_selection_without_a_workspace() {
        let command_first = parse(&[
            "job",
            "run",
            "steps.json",
            "--robot",
            "picker",
            "--purpose",
            "Inspect",
        ])
        .unwrap();
        assert_eq!(command_first.robot.as_deref(), Some("picker"));
    }

    #[test]
    fn the_job_example_in_the_help_is_a_valid_request() {
        let request: hebbian_rua::contracts::Job = serde_json::from_value(
            hebbian_rua::normalize_robot_tool_arguments(
                serde_json::from_str(job_request_example!()).expect("valid JSON"),
            )
            .expect("valid model units"),
        )
        .expect("the help example parses");
        assert_eq!(request.steps.len(), 2);
    }

    #[test]
    fn pose_preview_reads_a_batch_from_stdin() {
        let cli = parse(&["preview-pose", "-"]).expect("preview accepts stdin");
        let Command::PreviewPose { input } = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(input.path, std::path::Path::new("-"));
        assert!(!input.input_native);
    }

    #[test]
    fn expected_revisions_take_an_arm_and_a_revision() {
        let cli = parse(&[
            "state",
            "--expected-revision",
            "follower=3",
            "--expected-revision",
            "left=0",
        ])
        .unwrap();
        assert_eq!(
            cli.expected_revision,
            [("follower".to_owned(), 3), ("left".to_owned(), 0)]
        );
        assert_eq!(duplicate_expected_revision(&cli.expected_revision), None);
        assert_eq!(
            duplicate_expected_revision(&[("arm".to_owned(), 3), ("arm".to_owned(), 4)]),
            Some("arm")
        );
        assert!(parse(&["--expected-revision", "follower", "state"]).is_err());
        assert!(parse(&["--expected-revision", "follower=-1", "state"]).is_err());
        assert!(parse(&["--expected-revision", "=3", "state"]).is_err());
        assert!(parse(&["--expected-revision", "   =3", "state"]).is_err());
    }

    #[test]
    fn documented_auxiliary_commands_accept_their_public_arguments() {
        for arguments in [
            &["debug", "recording"][..],
            &["connect", "--no-record", "--foreground"],
            &["disconnect", "--all"],
            &["session", "status"],
            &["session", "list", "--last", "7d"],
            &["disable", "arm", "--immediately"],
            &["phone-invite", "table_left"],
            &["camera", "list"],
            &["camera", "snapshot", "wrist", "--out", "wrist.jpg"],
            &["debug", "traces", "list"],
            &["debug", "traces", "pull", "a.gz", "b.gz", "--output", "out"],
            &["job", "cancel", "seq-1"],
        ] {
            parse(arguments).unwrap_or_else(|error| panic!("{arguments:?}: {error}"));
        }
    }

    #[test]
    fn camera_snapshot_requires_an_output_path() {
        let error = parse(&["camera", "snapshot", "wrist"])
            .expect_err("omitting the snapshot destination must fail");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(error.to_string().contains("--out"));
    }
}
