mod camera_publish;
mod commands;
mod configuration;
mod connection;
mod doctor;
#[cfg(unix)]
mod enrollment;
mod hosted;
mod hosted_session;
mod interactive;
mod oauth;
mod operator;
mod output;
mod paths;
#[cfg(unix)]
mod runtime;
mod target;
mod telemetry;
mod update;
mod version;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{CommandFactory, FromArgMatches};
use hebbian_rua::contracts::{
    CameraInviteRequest, ClientName, CompilationOutcome, CompiledJob, Job, JobRun, JobRunPhase,
    ObservationAnswer, ObservationFrame, ObservationRequest, PosePreviewBatchResponse, PreviewPose,
    SessionQuery, SnapshotName, UnixNanos,
};
use hebbian_rua::{CommandOptions, Error, JobRunHandle, RuaClient};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use commands::{
    CameraCommand, Cli, Command, CompilationCommand, DebugCommand, JobCommand, MotionFileArgs,
    SessionCommand, TracesCommand, duplicate_expected_revision,
};
use output::{Failure, json_value, print_compactable};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let telemetry = telemetry::initialize();
    let result = run().await;
    hebbian_rua::telemetry::flush().await;
    telemetry::flush(telemetry);
    result
}

async fn run() -> ExitCode {
    let mut arguments = std::env::args_os();
    let executable = arguments.next();
    if executable.as_deref().is_some_and(|name| name == "rua auth") {
        return hosted::run_auth(arguments).await;
    }
    if executable
        .as_deref()
        .is_some_and(|name| name == "rua control-groups")
    {
        return hosted::run(arguments).await;
    }
    if executable
        .as_deref()
        .is_some_and(|name| name == "rua camera publish")
    {
        return camera_publish::run(arguments).await;
    }
    let configuration = executable
        .as_deref()
        .filter(|name| *name == "rua configuration")
        .map(|_| std::ffi::OsString::from("configuration"));
    let mut arguments = configuration.into_iter().chain(arguments).peekable();
    if let Some(first_argument) = arguments.peek()
        && first_argument.as_encoded_bytes().starts_with(b"-")
        && !matches!(
            first_argument.to_str(),
            Some("-h" | "--help" | "-V" | "--version")
        )
    {
        eprintln!(
            "error: put the command before its options. For example: rua state --robot ROBOT"
        );
        return ExitCode::from(2);
    }
    let client = Cli::command();
    #[cfg(unix)]
    let (client, arguments) = {
        let arguments = arguments.collect::<Vec<_>>();
        if let Some(status) = runtime::dispatch(&arguments).await {
            return status;
        }
        (runtime::commands(client), arguments)
    };
    let mut matches = client
        .subcommand(version::command())
        .subcommand(update::command())
        .subcommand(doctor::command())
        .subcommand(configuration::Configuration::command())
        .subcommand(operator::command())
        .subcommand(hosted::auth_command())
        .subcommand(hosted::control_groups_command())
        .subcommand(hosted::robot_command())
        .subcommand(hosted::workspaces_command())
        .subcommand(hosted::select_command())
        .no_binary_name(true)
        .get_matches_from(arguments);
    if let Some(updater) = matches.subcommand_matches("update") {
        return update::run(updater).await;
    }
    let show_update_notice = !matches.get_flag("raw")
        && matches.subcommand().is_none_or(|(_, arguments)| {
            !arguments
                .try_get_one::<bool>("json")
                .ok()
                .flatten()
                .copied()
                .unwrap_or_default()
        });
    let result = run_command(&mut matches).await;
    if show_update_notice && result == ExitCode::SUCCESS {
        update::notify().await;
    }
    result
}

async fn run_command(matches: &mut clap::ArgMatches) -> ExitCode {
    // WHY: Clearing the saved robot must work even when that file is unreadable.
    if matches
        .subcommand_matches("select")
        .is_some_and(|selection| selection.get_flag("clear"))
    {
        return hosted::clear_selection();
    }
    // WHY: Hosted commands resolve their own API origin or recover from broken saved sign-ins.
    if let Some(exit_code) = run_hosted_command(matches).await {
        return exit_code;
    }
    if let Some(version) = matches.subcommand_matches("version")
        && !version::needs_server(version)
    {
        return version::run_local(version);
    }
    let target = match target::Target::resolve(
        matches.get_one::<String>("api_url").map(String::as_str),
        matches.get_one::<String>("robot").map(String::as_str),
    )
    .await
    {
        Ok(target) => target,
        Err(error) => {
            let failure = Failure::from(error);
            eprintln!("{}", print_compactable(failure.to_json(), true));
            return failure.exit_code();
        }
    };
    if let Some(version) = matches.subcommand_matches("version") {
        return version::run(version, &target.api_url).await;
    }
    if let Some(diagnostics) = matches.subcommand_matches("doctor") {
        return doctor::run(diagnostics, &target).await;
    }
    if let Some(configuration) = matches.subcommand_matches("configuration") {
        return configuration::run(configuration, &target.api_url).await;
    }
    if let Some(operator) = matches.subcommand_matches("operator") {
        return operator::run(operator, &target.api_url).await;
    }
    if let Some(selection) = matches.subcommand_matches("select") {
        return hosted::run_select(selection, &target).await;
    }
    if let Some(robot) = matches.subcommand_matches("robot") {
        return hosted::run_robot(robot, &target).await;
    }
    let cli = Cli::from_arg_matches_mut(matches).unwrap_or_else(|error| error.exit());
    if let Some(control_group) = duplicate_expected_revision(&cli.expected_revision) {
        eprintln!("error: duplicate --expected-revision for control group {control_group:?}");
        return ExitCode::from(2);
    }
    // WHY: The compact view drops record IDs, and history searches need session IDs.
    let raw = cli.raw
        || matches!(
            cli.command,
            Command::Connect(_)
                | Command::Disconnect { .. }
                | Command::Session(_)
                | Command::Debug(
                    DebugCommand::Traces(TracesCommand::List)
                        | DebugCommand::Compilation(
                            CompilationCommand::Compile { .. }
                                | CompilationCommand::Inspect { .. }
                                | CompilationCommand::Import { .. }
                        )
                )
        );
    let camera_invite = matches!(cli.command, Command::Camera(CameraCommand::Invite { .. }));
    match execute(&target, cli).await {
        Ok(value) => {
            if camera_invite
                && !raw
                && let Some(url) = value.get("url").and_then(Value::as_str)
            {
                println!("{url}");
            } else {
                println!("{}", print_compactable(value, raw));
            }
            ExitCode::SUCCESS
        }
        Err(failure) => {
            eprintln!("{}", print_compactable(failure.to_json(), raw));
            failure.exit_code()
        }
    }
}

async fn run_hosted_command(matches: &clap::ArgMatches) -> Option<ExitCode> {
    match matches.subcommand()? {
        ("auth", arguments) => Some(hosted::run_auth_matches(arguments).await),
        ("control-groups", arguments) => Some(hosted::run_control_groups_matches(arguments).await),
        ("workspaces", arguments) => Some(hosted::run_workspaces_matches(arguments).await),
        _ => None,
    }
}

fn read_bearer_token() -> Result<Option<String>, Error> {
    std::env::var_os("RUA_API_TOKEN")
        .map(|token| {
            token
                .into_string()
                .map_err(|_| Error::Connection("invalid RUA bearer token".into()))
        })
        .transpose()
}

async fn execute(target: &target::Target, cli: Cli) -> Result<Value, Failure> {
    target::with_robot(target, async |server| {
        execute_with_client(server, target, cli).await
    })
    .await
}

async fn execute_with_client(
    server: &RuaClient,
    target: &target::Target,
    cli: Cli,
) -> Result<Value, Failure> {
    let session = Session {
        target,
        connection: cli.connection,
        options: CommandOptions {
            operation_id: None,
            trace_context: None,
            expected_revisions: cli.expected_revision.into_iter().collect(),
            ..CommandOptions::default()
        },
    };
    // WHY: Stopping and reading must not wait for anything else.
    if matches!(
        cli.command,
        Command::Enable { .. }
            | Command::Job(JobCommand::Run { .. })
            | Command::Debug(DebugCommand::Compilation(CompilationCommand::Run { .. }))
    ) {
        connection::attach(server, session.connection.as_ref()).await?;
    }
    dispatch(server, &session, cli.command).await
}

struct Session<'a> {
    target: &'a target::Target,
    connection: Option<ClientName>,
    options: CommandOptions,
}

async fn dispatch(
    server: &RuaClient,
    session: &Session<'_>,
    command: Command,
) -> Result<Value, Failure> {
    let options = || session.options.clone();
    match command {
        Command::Capabilities => json_value(&server.get_server_capabilities().await?),
        Command::Describe => json_value(&server.describe_robot().await?),
        Command::State => json_value(&server.get_state().await?),
        Command::Observation {
            control_group,
            camera,
            optional_camera,
            output,
        } => capture_observation(server, control_group, camera, optional_camera, &output).await,
        Command::Debug(DebugCommand::Operation { id }) => {
            json_value(&server.get_operation(&id).await?)
        }
        Command::Debug(DebugCommand::Compilation(command)) => {
            compilation(server, session, command).await
        }
        Command::Connect(arguments) => {
            connection::connect(
                server,
                session.target,
                &arguments,
                session.connection.as_ref(),
            )
            .await
        }
        Command::Disconnect { all } => {
            connection::disconnect(server, all, session.connection.as_ref()).await
        }
        Command::Enable { control_group } => {
            json_value(&server.enable_with(&control_group, options()).await?)
        }
        Command::ApproveRecovery { control_group } => json_value(
            &server
                .approve_recovery_with(&control_group, options())
                .await?,
        ),
        Command::Disable {
            control_group,
            immediately,
        } => json_value(&if immediately {
            server
                .disable_immediately_with(&control_group, options())
                .await?
        } else {
            server.disable_with(&control_group, options()).await?
        }),
        Command::Stop { control_group } => json_value(&server.stop(&control_group).await?),
        Command::ClearFault { control_group } => {
            json_value(&server.clear_fault_with(&control_group, options()).await?)
        }
        Command::PreviewPose { input } => {
            let request: PreviewBatchInput = read_json(&input)?;
            let candidates = request
                .poses
                .into_iter()
                .map(|candidate| (candidate.label, candidate.pose))
                .collect();
            let results = server
                .preview_pose_candidates(&request.control_group, candidates)
                .await?;
            json_value(&PosePreviewBatchResponse { results })
        }
        Command::Job(command) => job(server, session, command).await,
        Command::Session(SessionCommand::Status) => json_value(&server.get_session().await?),
        Command::Session(SessionCommand::List { last }) => {
            let from_unix_nano = last.map(|age| UnixNanos::now().minus(age));
            json_value(
                &server
                    .search_sessions(&SessionQuery {
                        from_unix_nano,
                        ..SessionQuery::default()
                    })
                    .await?,
            )
        }
        Command::Debug(DebugCommand::Recording) => json_value(&server.recording_status().await?),
        Command::Camera(command) => camera(server, command).await,
        Command::Debug(DebugCommand::Traces(command)) => traces(server, command).await,
    }
}

fn job_identity(handle: &JobRunHandle) -> Value {
    json!({"job_run_id": handle.id()})
}

fn job_wait_failure(handle: &JobRunHandle, error: Error) -> Failure {
    Failure::JobWait {
        job_run_id: handle.id().to_owned(),
        error,
    }
}

async fn capture_observation(
    server: &RuaClient,
    control_group: Vec<String>,
    camera: Vec<String>,
    optional_camera: Vec<String>,
    output: &Path,
) -> Result<Value, Failure> {
    let answer = server
        .capture_observation_http(&ObservationRequest {
            control_groups: control_group,
            required_cameras: parse_camera_names(camera)?,
            optional_cameras: parse_camera_names(optional_camera)?,
            wait: None,
        })
        .await?;
    match answer {
        ObservationAnswer::ObservationCaptured {
            state,
            cameras,
            missing_optional_cameras,
        } => {
            let frames = save_observation_frames(output, cameras)?;
            Ok(
                json!({"status": "observation_captured", "state": state, "cameras": frames, "missing_optional_cameras": missing_optional_cameras}),
            )
        }
        other @ (ObservationAnswer::ObservationControlGroupDisconnected { .. }
        | ObservationAnswer::ObservationRevisionChanged { .. }
        | ObservationAnswer::ObservationRequiredCameraUnavailable { .. }
        | ObservationAnswer::ObservationRecoveryEnded { .. }
        | ObservationAnswer::ObservationWaitTimedOut) => Err(Failure::Rejected {
            kind: "observation_failed".into(),
            detail: "server could not capture the observation".into(),
            record: json!(other),
        }),
    }
}

fn save_observation_frames(
    output: &Path,
    cameras: BTreeMap<String, ObservationFrame>,
) -> Result<serde_json::Map<String, Value>, Failure> {
    if !cameras.is_empty() {
        std::fs::create_dir_all(output).map_err(|error| Failure::Io(error.to_string()))?;
    }
    let mut frames = serde_json::Map::new();
    for (index, (name, frame)) in cameras.into_iter().enumerate() {
        let bytes = STANDARD
            .decode(&frame.jpeg_base64)
            .map_err(|error| Failure::Io(format!("invalid camera frame: {error}")))?;
        let path = output.join(format!("{index:03}.jpg"));
        write_file(&path, &bytes)?;
        frames.insert(name, json!({"path": path, "captured_at_unix_ns": frame.captured_at_unix_ns, "retrieved_between_unix_seconds": frame.retrieved_between_unix_seconds}));
    }
    Ok(frames)
}

fn parse_camera_names(names: Vec<String>) -> Result<Vec<SnapshotName>, Failure> {
    names
        .into_iter()
        .map(|name| SnapshotName::try_from(name).map_err(|error| Failure::Usage(error.to_string())))
        .collect()
}

async fn compilation(
    server: &RuaClient,
    session: &Session<'_>,
    command: CompilationCommand,
) -> Result<Value, Failure> {
    match command {
        CompilationCommand::Compile { input } => {
            compilation_outcome(server.compile_job(&read_json(&input)?).await?)
        }
        CompilationCommand::Import { path } => {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| Failure::Io(format!("{}: {error}", path.display())))?;
            let artifact: CompiledJob = serde_json::from_str(&text)
                .map_err(|error| Failure::Usage(format!("{}: {error}", path.display())))?;
            compilation_outcome(server.import_compiled_job(&artifact).await?)
        }
        CompilationCommand::Inspect { id } => json_value(&server.inspect_compiled_job(&id).await?),
        CompilationCommand::Run {
            id,
            prior_job_run,
            purpose,
            submission,
        } => {
            let handle = server
                .start_compiled_job_execution(
                    &id,
                    session.options.expected_revisions.clone(),
                    prior_job_run,
                    Vec::new(),
                    purpose,
                )
                .await?;
            if submission.no_wait {
                return Ok(job_identity(&handle));
            }
            let record = handle
                .wait()
                .await
                .map_err(|error| job_wait_failure(&handle, error))?;
            require_completed_job_run(&record)?;
            Ok(json!({"job_run_id": record.id, "result": record}))
        }
    }
}

fn compilation_outcome(outcome: CompilationOutcome) -> Result<Value, Failure> {
    match outcome {
        CompilationOutcome::Compiled { artifact } => json_value(&*artifact),
        rejected @ CompilationOutcome::Rejected { .. } => Err(Failure::Rejected {
            kind: "compilation_rejected".into(),
            detail: "server rejected the compilation".into(),
            record: json!(rejected),
        }),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewBatchInput {
    control_group: String,
    poses: Vec<PreviewCandidateInput>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewCandidateInput {
    #[serde(default)]
    label: Option<String>,
    pose: PreviewPose,
}

async fn job(
    server: &RuaClient,
    session: &Session<'_>,
    command: JobCommand,
) -> Result<Value, Failure> {
    match command {
        JobCommand::Run {
            path,
            input_native,
            control_group,
            interactive: _,
            takeover,
            camera,
            purpose,
            submission,
        } => {
            if let Some(control_group) = control_group {
                return interactive::run(
                    server,
                    &control_group,
                    takeover,
                    session
                        .options
                        .expected_revisions
                        .get(&control_group)
                        .copied(),
                )
                .await;
            }
            let input = MotionFileArgs {
                path: path.ok_or_else(|| Failure::Usage("Missing job file".into()))?,
                input_native,
            };
            let purpose = purpose.ok_or_else(|| Failure::Usage("Missing purpose".into()))?;
            let request: Job = read_json(&input)?;
            let cameras = parse_camera_names(camera)?;
            let capture_requested = !cameras.is_empty();
            let handle = server
                .start_job_execution_with(
                    request,
                    purpose,
                    hebbian_rua::JobSubmissionOptions {
                        expected_revisions: session.options.expected_revisions.clone(),
                        capture_cameras: cameras,
                        ..Default::default()
                    },
                )
                .await?;
            if submission.no_wait {
                return Ok(job_identity(&handle));
            }
            let record = handle
                .wait()
                .await
                .map_err(|error| job_wait_failure(&handle, error))?;
            require_completed_job_run(&record)?;
            if capture_requested {
                Ok(json!({"job_run_id": record.id, "result": record}))
            } else {
                json_value(&record)
            }
        }
        JobCommand::Cancel { id } => {
            let mut record = server.inspect_run(&id).await?;
            if record.phase.is_active() {
                server.cancel_job_run(&id).await?;
                record = server.wait_for_job_run(&id).await?;
            }
            json_value(&record)
        }
        JobCommand::Inspect { id } => json_value(&server.inspect_run(&id).await?),
        JobCommand::Trace { id } => json_value(&server.inspect_execution_trace(&id).await?),
        JobCommand::Images { id, output } => job_images(server, &id, &output).await,
    }
}

async fn job_images(server: &RuaClient, id: &str, output: &Path) -> Result<Value, Failure> {
    let Some(history) = server.get_job_camera_history(id).await? else {
        return Ok(Value::Null);
    };
    if !history.images.is_empty() {
        std::fs::create_dir_all(output).map_err(|error| Failure::Io(error.to_string()))?;
    }
    let mut images = Vec::with_capacity(history.images.len());
    for (index, image) in history.images.into_iter().enumerate() {
        let bytes = STANDARD
            .decode(&image.frame.jpeg_base64)
            .map_err(|error| Failure::Io(format!("invalid camera frame: {error}")))?;
        let path = output.join(format!("{index:03}.jpg"));
        write_file(&path, &bytes)?;
        images.push(json!({"camera": image.camera, "path": path, "elapsed_seconds": image.elapsed_seconds, "boundary": image.boundary, "captured_at_unix_ns": image.frame.captured_at_unix_ns, "retrieved_between_unix_seconds": image.frame.retrieved_between_unix_seconds}));
    }
    Ok(
        json!({"expires_in_seconds": history.expires_in_seconds, "missed_samples": history.missed_samples, "truncated": history.truncated, "images": images}),
    )
}

fn require_completed_job_run(record: &JobRun) -> Result<(), Failure> {
    match &record.phase {
        JobRunPhase::Stopped { failure } => Err(Failure::JobRunStopped {
            detail: failure.detail().to_owned(),
            record: json!(record),
        }),
        JobRunPhase::Canceled { .. } => Err(Failure::JobRunStopped {
            detail: "Job canceled".into(),
            record: json!(record),
        }),
        JobRunPhase::Preparing { .. }
        | JobRunPhase::DispatchIntent { .. }
        | JobRunPhase::Running { .. }
        | JobRunPhase::Stopping { .. }
        | JobRunPhase::Canceling { .. }
        | JobRunPhase::Completed => Ok(()),
    }
}

async fn camera(server: &RuaClient, command: CameraCommand) -> Result<Value, Failure> {
    match command {
        CameraCommand::Invite { label } => {
            json_value(&server.camera_invite(&CameraInviteRequest { label }).await?)
        }
        CameraCommand::List => json_value(&server.list_cameras().await?),
        CameraCommand::Snapshot { name, out } => {
            let frame = server.camera_jpeg(&name).await?;
            write_file(&out, &frame.jpeg)?;
            json_value(&json!({
                "path": out,
                "bytes": frame.jpeg.len(),
                "captured_at_unix_ns": frame.captured_at_unix_ns,
            }))
        }
    }
}

async fn traces(server: &RuaClient, command: TracesCommand) -> Result<Value, Failure> {
    match command {
        TracesCommand::List => json_value(&server.list_traces().await?),
        TracesCommand::Pull {
            mut trace_ids,
            output,
        } => {
            if trace_ids.is_empty() {
                trace_ids = server
                    .list_traces()
                    .await?
                    .into_iter()
                    .map(|trace| trace.id)
                    .collect();
            }
            for trace_id in &trace_ids {
                if trace_id.is_empty()
                    || !trace_id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                {
                    return Err(Failure::Usage(format!("Invalid trace ID {trace_id:?}")));
                }
            }
            std::fs::create_dir_all(&output).map_err(|error| Failure::Io(error.to_string()))?;
            let mut written = Vec::new();
            for trace_id in trace_ids {
                let response = server.get_trace_file(&trace_id).await?;
                let extension = if response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .is_some_and(|value| value == "application/mcap")
                {
                    "mcap"
                } else {
                    "jsonl.gz"
                };
                let destination = output.join(format!("{trace_id}.{extension}"));
                save_trace(response, &destination).await?;
                written.push(destination);
            }
            json_value(&written)
        }
    }
}

async fn save_trace(mut response: reqwest::Response, destination: &Path) -> Result<(), Failure> {
    let io_failure =
        |error: std::io::Error| Failure::Io(format!("{}: {error}", destination.display()));
    let directory = destination.parent().unwrap_or(Path::new("."));
    let mut pending = tempfile::NamedTempFile::new_in(directory).map_err(io_failure)?;
    while let Some(chunk) = response.chunk().await.map_err(Error::from)? {
        pending.write_all(&chunk).map_err(io_failure)?;
    }
    pending
        .persist(destination)
        .map_err(|error| io_failure(error.error))?;
    Ok(())
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    std::fs::write(path, bytes).map_err(|error| Failure::Io(format!("{}: {error}", path.display())))
}

fn read_json<T: DeserializeOwned>(request: &MotionFileArgs) -> Result<T, Failure> {
    let input = request.path.as_path();
    let text = if input == Path::new("-") {
        std::io::read_to_string(std::io::stdin())
    } else {
        std::fs::read_to_string(input)
    }
    .map_err(|error| Failure::Io(format!("{}: {error}", input.display())))?;
    let usage =
        |error: &dyn std::fmt::Display| Failure::Usage(format!("{}: {error}", input.display()));
    let arguments = serde_json::from_str(&text).map_err(|error| usage(&error))?;
    let arguments = if request.input_native {
        arguments
    } else {
        hebbian_rua::normalize_robot_tool_arguments(arguments).map_err(|error| usage(&error))?
    };
    serde_json::from_value(arguments).map_err(|error| usage(&error))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "Test setup and assertions fail the test on error."
)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn trace_download_only_replaces_destination_after_complete_response() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let gzip: &[u8] = &[
            31, 139, 8, 0, 0, 0, 0, 0, 2, 3, 43, 41, 74, 76, 78, 5, 0, 161, 213, 91, 49, 5, 0, 0, 0,
        ];
        let output = tempfile::tempdir().unwrap();
        let destination = output.path().join("trace.gz");
        for complete in [false, true] {
            std::fs::write(&destination, b"previous").unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    gzip.len()
                )
                .unwrap();
                socket
                    .write_all(if complete { gzip } else { &gzip[..10] })
                    .unwrap();
            });
            let response = reqwest::get(format!("http://{address}")).await.unwrap();
            let result = save_trace(response, &destination).await;
            server.join().unwrap();
            assert_eq!(result.is_ok(), complete);
            assert_eq!(
                std::fs::read(&destination).unwrap(),
                if complete { gzip } else { b"previous" }
            );
            assert_eq!(std::fs::read_dir(output.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn observation_frames_keep_camera_names_out_of_file_paths() {
        let root =
            std::env::temp_dir().join(format!("rua-observation-paths-{}", std::process::id()));
        let output = root.join("images");
        let camera_name = "sim_nested/../../outside";
        let frame = ObservationFrame {
            jpeg_base64: STANDARD.encode(b"frame"),
            captured_at_unix_ns: Some("123".into()),
            retrieved_between_unix_seconds: [1.0, 2.0],
        };
        let frames =
            save_observation_frames(&output, BTreeMap::from([(camera_name.into(), frame)]))
                .expect("frame is saved");
        assert_eq!(frames[camera_name]["path"], json!(output.join("000.jpg")));
        assert_eq!(std::fs::read(output.join("000.jpg")).unwrap(), b"frame");
        assert!(!root.join("outside.jpg").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
