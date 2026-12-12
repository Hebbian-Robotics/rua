mod camera_publish;
mod commands;
mod configuration;
mod doctor;
mod hosted;
mod hosted_session;
mod oauth;
mod output;
mod version;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{CommandFactory, FromArgMatches};
use hebbian_rua::contracts::{
    CompilationOutcome, CompiledJob, Job, JobRun, JobRunPhase, JointSpeed, MoveArmsCommand,
    ObservationAnswer, ObservationFrame, ObservationRequest, PhoneInviteRequest, PreviewPose,
    RobotCommand, SnapshotName,
};
use hebbian_rua::{CommandOptions, ConnectOptions, Error, JobRunHandle, RuaClient};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use commands::{
    CameraCommand, Cli, Command, CompilationCommand, DebugCommand, JobCommand, JointArgs,
    MotionFileArgs, PoseArgs, RecordCommand, TracesCommand, TrajectoryArgs,
    duplicate_expected_revision,
};
use output::{Failure, json_value, print_compactable};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut arguments = std::env::args_os();
    let executable = arguments.next();
    if executable.as_deref().is_some_and(|name| name == "rua auth") {
        return hosted::run_auth(arguments).await;
    }
    if executable.as_deref().is_some_and(|name| name == "rua arms") {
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
    let arguments = configuration.into_iter().chain(arguments);
    let mut matches = Cli::command()
        .subcommand(version::command())
        .subcommand(doctor::command())
        .subcommand(configuration::Configuration::command())
        .subcommand(hosted::auth_command())
        .subcommand(hosted::arms_command())
        .no_binary_name(true)
        .get_matches_from(arguments);
    if let Some(version) = matches.subcommand_matches("version") {
        let server = matches
            .get_one::<String>("server")
            .map_or(hebbian_rua::DEFAULT_SERVER, String::as_str);
        return version::run(version, server).await;
    }
    if let Some(diagnostics) = matches.subcommand_matches("doctor") {
        let server = matches
            .get_one::<String>("server")
            .map_or(hebbian_rua::DEFAULT_SERVER, String::as_str);
        return doctor::run(diagnostics, server).await;
    }
    if let Some(configuration) = matches.subcommand_matches("configuration") {
        let server = matches
            .get_one::<String>("server")
            .map_or(hebbian_rua::DEFAULT_SERVER, String::as_str);
        return configuration::run(configuration, server).await;
    }
    if let Some(auth) = matches.subcommand_matches("auth") {
        return hosted::run_auth_matches(auth).await;
    }
    if let Some(arms) = matches.subcommand_matches("arms") {
        return hosted::run_arms_matches(arms).await;
    }
    let cli = Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit());
    if let Some(arm) = duplicate_expected_revision(&cli.expected_revision) {
        eprintln!("error: duplicate --expected-revision for arm {arm:?}");
        return ExitCode::from(2);
    }
    let raw = cli.raw
        || matches!(
            cli.command,
            Command::Debug(
                DebugCommand::Traces(TracesCommand::List)
                    | DebugCommand::Compilation(
                        CompilationCommand::Compile { .. }
                            | CompilationCommand::Inspect { .. }
                            | CompilationCommand::Import { .. }
                    )
            )
        );
    let invite_url_only = matches!(cli.command, Command::PhoneInvite { .. }) && !raw;
    match execute(cli).await {
        Ok(value) => {
            if invite_url_only && let Some(url) = value.get("url").and_then(Value::as_str) {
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

fn read_bearer_token() -> Result<Option<String>, Error> {
    std::env::var_os("HEBBIAN_RUA_BEARER_TOKEN")
        .map(|token| {
            token
                .into_string()
                .map_err(|_| Error::Connection("invalid RUA bearer token".into()))
        })
        .transpose()
}

async fn execute(cli: Cli) -> Result<Value, Failure> {
    let options = ConnectOptions {
        server: cli.server.clone(),
        run_after: None,
    };
    with_server_client(options, async |server| {
        execute_with_client(server, cli).await
    })
    .await
}

async fn with_server_client<T, E: From<Error>>(
    options: ConnectOptions,
    request: impl AsyncFnOnce(&RuaClient) -> Result<T, E>,
) -> Result<T, E> {
    let explicit_token = read_bearer_token()?;
    if explicit_token.is_none()
        && let Some(origin) = hosted_session::signed_in_robot_origin(&options.server).await?
    {
        let credentials = std::sync::Arc::new(hosted_session::RobotSession::new(origin)?);
        let provider = std::sync::Arc::clone(&credentials);
        let connection = RuaClient::open_with_token_provider(options, move || {
            let provider = std::sync::Arc::clone(&provider);
            async move { provider.bearer().await }
        });
        let result = match connection {
            Ok(server) => request(&server).await,
            Err(error) => Err(error.into()),
        };
        credentials.finish_refresh().await;
        return result;
    }

    let server = RuaClient::open_with_token(options, explicit_token.as_deref())?;
    request(&server).await
}

async fn execute_with_client(server: &RuaClient, cli: Cli) -> Result<Value, Failure> {
    let session = Session {
        options: CommandOptions {
            operation_id: None,
            trace_context: None,
            expected_revisions: cli.expected_revision.into_iter().collect(),
            ..CommandOptions::default()
        },
    };
    dispatch(server, &session, cli.command).await
}

struct Session {
    options: CommandOptions,
}

async fn dispatch(
    server: &RuaClient,
    session: &Session,
    command: Command,
) -> Result<Value, Failure> {
    let options = || session.options.clone();
    match command {
        Command::Capabilities => json_value(&server.get_server_capabilities().await?),
        Command::Describe => json_value(&server.describe_robot().await?),
        Command::State => json_value(&server.get_state().await?),
        Command::Observation {
            arm,
            camera,
            optional_camera,
            output,
        } => capture_observation(server, arm, camera, optional_camera, &output).await,
        Command::Debug(DebugCommand::Operation { id }) => {
            json_value(&server.get_operation(&id).await?)
        }
        Command::Debug(DebugCommand::Compilation(command)) => {
            compilation(server, session, command).await
        }
        Command::Enable { arm } => json_value(&server.enable_with(&arm, options()).await?),
        Command::ApproveRecovery { arm } => {
            json_value(&server.approve_recovery_with(&arm, options()).await?)
        }
        Command::Disable { arm } => json_value(&server.disable_with(&arm, options()).await?),
        Command::Stop { arm } => json_value(&server.stop(&arm).await?),
        Command::ClearFault { arm } => json_value(&server.clear_fault_with(&arm, options()).await?),
        Command::Rehome { arm, submission } => {
            let handle = server
                .start_motion_command(&arm, RobotCommand::Rehome, options())
                .await?;
            motion_result(handle, submission.no_wait).await
        }
        Command::MoveJoints {
            arm,
            joints,
            trajectory,
            submission,
        } => {
            move_joints(
                server,
                session,
                &arm,
                joints,
                trajectory,
                submission.no_wait,
            )
            .await
        }
        Command::MovePose {
            arm,
            pose,
            trajectory,
            submission,
        } => move_pose(server, session, &arm, pose, trajectory, submission.no_wait).await,
        Command::MoveArms { input, submission } => {
            move_arms(server, session, &input, submission.no_wait).await
        }
        Command::Gripper {
            arm,
            opening,
            submission,
        } => move_gripper(server, &arm, opening, options(), submission.no_wait).await,
        Command::PreviewPose {
            arm,
            pose,
            trajectory,
        } => {
            let mut preview = pose.preview();
            preview.max_joint_speed = requested_speed(trajectory.speed_radians())?;
            preview.max_joint_acceleration = trajectory.acceleration_radians();
            preview.max_joint_jerk = trajectory.jerk_radians();
            json_value(&server.preview_pose(&arm, preview).await?)
        }
        Command::PreviewPoses { arm, input } => {
            let candidates: Vec<PreviewCandidateInput> = read_json(&input)?;
            let candidates = candidates
                .into_iter()
                .map(|candidate| (candidate.label, candidate.pose))
                .collect();
            json_value(&server.preview_pose_candidates(&arm, candidates).await?)
        }
        Command::Job(command) => job(server, session, command).await,
        Command::Debug(DebugCommand::Record(command)) => record(server, command).await,
        Command::PhoneInvite { label } => {
            json_value(&server.phone_invite(&PhoneInviteRequest { label }).await?)
        }
        Command::Camera(command) => camera(server, command).await,
        Command::Debug(DebugCommand::Traces(command)) => traces(server, command).await,
    }
}

async fn move_joints(
    server: &RuaClient,
    session: &Session,
    arm: &str,
    joints: JointArgs,
    trajectory: TrajectoryArgs,
    no_wait: bool,
) -> Result<Value, Failure> {
    let options = motion_options(session, &trajectory);
    let command = RobotCommand::MoveToJoints {
        joints: joints.into_radians(),
        max_joint_speed: requested_speed(trajectory.speed_radians())?,
        max_joint_acceleration: options.max_joint_acceleration,
        max_joint_jerk: options.max_joint_jerk,
    };
    let handle = server.start_motion_command(arm, command, options).await?;
    motion_result(handle, no_wait).await
}

async fn move_pose(
    server: &RuaClient,
    session: &Session,
    arm: &str,
    pose: PoseArgs,
    trajectory: TrajectoryArgs,
    no_wait: bool,
) -> Result<Value, Failure> {
    let options = motion_options(session, &trajectory);
    let orientation = match pose.orientation() {
        Some(orientation) => orientation,
        None => server.current_orientation(arm).await?,
    };
    let command = RobotCommand::MoveToPose {
        position: pose.position_metres(),
        orientation,
        max_joint_speed: requested_speed(trajectory.speed_radians())?,
        max_joint_acceleration: options.max_joint_acceleration,
        max_joint_jerk: options.max_joint_jerk,
    };
    let handle = server.start_motion_command(arm, command, options).await?;
    motion_result(handle, no_wait).await
}

async fn move_arms(
    server: &RuaClient,
    session: &Session,
    input: &MotionFileArgs,
    no_wait: bool,
) -> Result<Value, Failure> {
    let command: MoveArmsCommand = read_json(input)?;
    let handle = server
        .start_arm_group(command, session.options.clone())
        .await?;
    if no_wait {
        return Ok(job_identity(&handle));
    }
    json_value(
        &handle
            .wait_for_commands()
            .await
            .map_err(|error| job_wait_failure(&handle, error))?,
    )
}

async fn move_gripper(
    server: &RuaClient,
    arm: &str,
    opening: f64,
    options: CommandOptions,
    no_wait: bool,
) -> Result<Value, Failure> {
    let opening = hebbian_rua::contracts::GripperOpening::try_from(opening)
        .map_err(|error| Failure::Usage(error.to_string()))?;
    let command = RobotCommand::SetGripper {
        opening,
        max_joint_speed: None,
    };
    let handle = server.start_motion_command(arm, command, options).await?;
    motion_result(handle, no_wait).await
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

async fn motion_result(handle: JobRunHandle, no_wait: bool) -> Result<Value, Failure> {
    if no_wait {
        return Ok(job_identity(&handle));
    }
    json_value(
        &handle
            .wait_for_command()
            .await
            .map_err(|error| job_wait_failure(&handle, error))?,
    )
}

async fn capture_observation(
    server: &RuaClient,
    arm: Vec<String>,
    camera: Vec<String>,
    optional_camera: Vec<String>,
    output: &Path,
) -> Result<Value, Failure> {
    let answer = server
        .capture_observation_http(&ObservationRequest {
            arms: arm,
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
        other => Err(Failure::Rejected {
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
    session: &Session,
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

fn requested_speed(speed: Option<f64>) -> Result<Option<JointSpeed>, Failure> {
    speed
        .map(JointSpeed::new)
        .transpose()
        .map_err(|error| Failure::Usage(error.to_string()))
}

fn motion_options(session: &Session, trajectory: &TrajectoryArgs) -> CommandOptions {
    CommandOptions {
        max_joint_acceleration: trajectory.acceleration_radians(),
        max_joint_jerk: trajectory.jerk_radians(),
        ..session.options.clone()
    }
}

#[derive(serde::Deserialize)]
struct PreviewCandidateInput {
    #[serde(default)]
    label: Option<String>,
    #[serde(flatten)]
    pose: PreviewPose,
}

async fn job(server: &RuaClient, session: &Session, command: JobCommand) -> Result<Value, Failure> {
    match command {
        JobCommand::Run {
            input,
            camera,
            purpose,
            submission,
        } => {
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

async fn record(server: &RuaClient, command: RecordCommand) -> Result<Value, Failure> {
    match command {
        RecordCommand::Start => json_value(&json!({"name": server.start_recording().await?})),
        RecordCommand::Stop { name } => {
            server.stop_recording(name.as_deref()).await?;
            json_value(&json!({"name": name, "stop_requested": true}))
        }
        RecordCommand::Status => json_value(&server.recording_status().await?),
    }
}

async fn camera(server: &RuaClient, command: CameraCommand) -> Result<Value, Failure> {
    match command {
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
                let destination = output.join(format!("{trace_id}.jsonl.gz"));
                save_trace(server.get_trace_file(&trace_id).await?, &destination).await?;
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
