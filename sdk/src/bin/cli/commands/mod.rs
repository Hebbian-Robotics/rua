//! The command line: what each command takes, and how its arguments become
//! contract types. `--help` is the agent's manual, so it carries units and examples.
#![allow(
    clippy::doc_markdown,
    reason = "CLI help text is prose for agents, not item documentation."
)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::LazyLock;

use clap::{Args, Parser, Subcommand};
use hebbian_rua::DEFAULT_SERVER;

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
    /// The RUA server URL.
    #[arg(long, global = true, env = "HEBBIAN_RUA_SERVER_URL", default_value = DEFAULT_SERVER, value_name = "URL")]
    pub server: String,
    /// Select a hosted robot by UUID, personal alias, or location.
    #[arg(long, global = true)]
    pub robot: Option<String>,
    /// Limit hosted robot lookup to this workspace name or UUID.
    #[arg(long, global = true, requires = "robot")]
    pub workspace: Option<String>,
    /// Print the server's full records in their native units instead of the compact
    /// millimetre and degree form.
    #[arg(long, global = true)]
    pub raw: bool,
    /// Refuse a power or motion command as stale once an arm's revision has moved on, so
    /// nothing acts on an interrupted view (an interlock raised since you read `state`).
    /// `ARM=REVISION` from state's `revision`; repeatable. Not applied to `stop`.
    #[arg(long, global = true, value_name = "ARM=REVISION", value_parser = parse_expected_revision)]
    pub expected_revision: Vec<(String, u64)>,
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
    /// Preflight, then enable the arm holding its current pose.
    ///
    /// Example: rua enable arm
    Enable { arm: String },
    /// Approve recovery after inspecting and supporting the arm, once it has faulted or been
    /// disabled and the server is waiting for approval (`recovery_issue` in state).
    ///
    /// Example: rua approve-recovery arm
    ApproveRecovery { arm: String },
    /// Turn torque off where the arm is; an unsupported arm falls.
    ///
    /// Example: rua disable arm
    Disable { arm: String },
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

#[derive(Debug, Subcommand)]
pub enum DebugCommand {
    /// Inspect the retained status of an operation by ID.
    Operation { id: String },
    /// Compile, inspect, import or run a retained job.
    #[command(subcommand)]
    Compilation(CompilationCommand),
    /// Record the server: spans, state and video.
    #[command(subcommand)]
    Record(RecordCommand),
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
        #[command(flatten)]
        input: MotionFileArgs,
        /// Sample this camera during the job; repeat for multiple cameras.
        #[arg(long)]
        camera: Vec<String>,
        /// A short description of what this job should accomplish.
        #[arg(long)]
        purpose: String,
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
pub enum RecordCommand {
    /// Start recording and print the name after the first server snapshot.
    ///
    /// Example: rua debug record start
    Start,
    /// Stop the active recording and wait for local finalization. Pass a name to stop only that recording.
    Stop { name: Option<String> },
    /// Print the recorder state as JSON, with a recording name when available.
    ///
    /// Example: rua debug record status
    Status,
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
    fn robot_selection_accepts_command_first_and_legacy_syntax() {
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
        assert_eq!(command_first.workspace, None);

        let legacy = parse(&["--workspace", "Lab", "--robot", "picker", "state"]).unwrap();
        assert_eq!(legacy.robot.as_deref(), Some("picker"));
        assert_eq!(legacy.workspace.as_deref(), Some("Lab"));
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
            "--expected-revision",
            "follower=3",
            "--expected-revision",
            "left=0",
            "state",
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
            &["debug", "record", "start"][..],
            &["debug", "record", "status"],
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
