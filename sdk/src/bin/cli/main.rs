mod camera_publish;
mod commands;
mod hosted;
mod hosted_session;
mod oauth;
mod output;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{CommandFactory, FromArgMatches};
use hebbian_rua::contracts::{
    CompilationOutcome, CompiledJob, Job, JobContinuation, JobRun, JobRunPhase, JointSpeed,
    LeaseHolder, MoveArmsCommand, ObservationAnswer, ObservationFrame, ObservationRequest,
    PhoneInviteRequest, PreviewPose, SnapshotName,
};
use hebbian_rua::{CommandOptions, ConnectOptions, Error, LeaseGuard, LeaseRequest, RuaClient};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use commands::{
    CameraCommand, Cli, Command, CompilationCommand, JobCommand, LeaseCommand, MotionFileArgs,
    RecordCommand, TracesCommand, TrajectoryArgs, duplicate_expected_revision,
};
use output::{Failure, json_value, print_compactable};

// WHY: Release even when the operation fails; preserve the original operation error.
macro_rules! with_motion_lease {
    ($server:expr, $session:expr, $lease:ident, $operation:expr) => {{
        let $lease = motion_lease($server, $session).await?;
        let result: Result<_, Failure> = async { $operation }.await;
        let release_result = $lease.return_lease().await;
        match result {
            Ok(value) => {
                release_result?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }};
}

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
    let command = Cli::command();
    let mut matches = if executable
        .as_deref()
        .and_then(|name| Path::new(name).file_name())
        .is_some_and(|name| name.eq_ignore_ascii_case("rua.exe"))
    {
        let mut launcher_matches = clap::Command::new("rua")
            .bin_name("rua")
            .version(env!("CARGO_PKG_VERSION"))
            .about("Command-line client for a running RUA server")
            .after_help(
                "To run the RUA server on this PC, see the RUA Windows with WSL2 setup guide.",
            )
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(command.name("client"))
            .no_binary_name(true)
            .get_matches_from(arguments);
        let Some((_, client_matches)) = launcher_matches.remove_subcommand() else {
            return ExitCode::from(2);
        };
        client_matches
    } else {
        let command = if executable.is_some_and(|name| name == "rua client") {
            command.bin_name("rua client")
        } else {
            command
        };
        command.no_binary_name(true).get_matches_from(arguments)
    };
    let cli = Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit());
    if let Some(arm) = duplicate_expected_revision(&cli.expected_revision) {
        eprintln!("error: duplicate --expected-revision for arm {arm:?}");
        return ExitCode::from(2);
    }
    let raw = cli.raw
        || matches!(
            cli.command,
            Command::Traces(TracesCommand::List)
                | Command::Compilation(
                    CompilationCommand::Compile { .. }
                        | CompilationCommand::Inspect { .. }
                        | CompilationCommand::Import { .. }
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
    let explicit_token = read_bearer_token()?;
    if explicit_token.is_none()
        && let Some(origin) = hosted_session::signed_in_robot_origin(&options.server).await?
    {
        let credentials = std::sync::Arc::new(hosted_session::RobotSession::new(origin)?);
        let provider = std::sync::Arc::clone(&credentials);
        let connection = RuaClient::connect_with_token_provider(options, move || {
            let provider = std::sync::Arc::clone(&provider);
            async move { provider.bearer().await }
        })
        .await;
        let result = match connection {
            Ok((server, _)) => execute_connected(&server, cli).await,
            Err(error) => Err(error.into()),
        };
        credentials.finish_refresh().await;
        return result;
    }

    let (server, _) = RuaClient::connect_with_token(options, explicit_token.as_deref()).await?;
    execute_connected(&server, cli).await
}

async fn execute_connected(server: &RuaClient, cli: Cli) -> Result<Value, Failure> {
    let session = Session {
        options: CommandOptions {
            operation_id: None,
            trace_context: None,
            expected_revisions: cli.expected_revision.into_iter().collect(),
            ..CommandOptions::default()
        },
        take_lease: cli.take_lease,
    };
    match dispatch(server, &session, cli.command).await {
        Err(Failure::Sdk {
            error: error @ Error::Refused { .. },
            ..
        }) => {
            // WHY: A refusal for the lease names the holder; looking it up is best effort.
            let holder = server
                .get_state()
                .await
                .ok()
                .and_then(|state| state.lease)
                .map(Box::new);
            Err(Failure::Sdk { error, holder })
        }
        result => result,
    }
}

struct Session {
    options: CommandOptions,
    take_lease: bool,
}

async fn dispatch(
    server: &RuaClient,
    session: &Session,
    command: Command,
) -> Result<Value, Failure> {
    let options = || session.options.clone();
    match command {
        Command::State => json_value(&server.get_state().await?),
        Command::Observation {
            arm,
            camera,
            optional_camera,
            output,
        } => capture_observation(server, arm, camera, optional_camera, &output).await,
        Command::Operation { id } => json_value(&server.get_operation(&id).await?),
        Command::Compilation(command) => compilation(server, session, command).await,
        Command::Enable { arm } => json_value(&server.enable_with(&arm, options()).await?),
        Command::ApproveRecovery { arm } => {
            json_value(&server.approve_recovery_with(&arm, options()).await?)
        }
        Command::Disable { arm } => json_value(&server.disable_with(&arm, options()).await?),
        Command::Stop { arm } => json_value(&server.stop(&arm).await?),
        Command::ClearFault { arm } => json_value(&server.clear_fault_with(&arm, options()).await?),
        Command::Rehome { arm } => json_value(&with_motion_lease!(server, session, lease, {
            Ok(lease.rehome_with(&arm, options()).await?)
        })?),
        Command::MoveJoints {
            arm,
            joints,
            trajectory,
        } => {
            let move_options = motion_options(session, &trajectory);
            let speed = requested_speed(trajectory.speed_radians())?;
            json_value(&with_motion_lease!(server, session, lease, {
                Ok(lease
                    .move_to_joints_with(&arm, joints.into_radians(), speed, move_options)
                    .await?)
            })?)
        }
        Command::MovePose {
            arm,
            pose,
            trajectory,
        } => {
            let move_options = motion_options(session, &trajectory);
            let speed = requested_speed(trajectory.speed_radians())?;
            json_value(&with_motion_lease!(server, session, lease, {
                Ok(lease
                    .move_to_pose_keeping_orientation_with(
                        &arm,
                        pose.position_metres(),
                        pose.orientation(),
                        speed,
                        move_options,
                    )
                    .await?)
            })?)
        }
        Command::MoveArms { input } => move_arms(server, session, &input).await,
        Command::Gripper { arm, opening } => {
            let opening = hebbian_rua::contracts::GripperOpening::try_from(opening)
                .map_err(|error| Failure::Usage(error.to_string()))?;
            json_value(&with_motion_lease!(server, session, lease, {
                Ok(lease
                    .set_gripper_with(&arm, opening, None, options())
                    .await?)
            })?)
        }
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
        Command::Lease(LeaseCommand::Status) => json_value(&server.lease_status().await?),
        Command::Lease(LeaseCommand::Revoke) => {
            server.revoke_lease().await?;
            json_value(&json!({"revoked": true}))
        }
        Command::Record(command) => record(server, command).await,
        Command::PhoneInvite { label } => {
            json_value(&server.phone_invite(&PhoneInviteRequest { label }).await?)
        }
        Command::Camera(command) => camera(server, command).await,
        Command::Traces(command) => traces(server, command).await,
    }
}

async fn move_arms(
    server: &RuaClient,
    session: &Session,
    input: &MotionFileArgs,
) -> Result<Value, Failure> {
    let command: MoveArmsCommand = read_json(input)?;
    json_value(&with_motion_lease!(server, session, lease, {
        Ok(lease
            .run_arms_with(command, session.options.clone())
            .await?)
    })?)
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
            next_step,
            purpose,
        } => {
            let continuation = match (prior_job_run, next_step) {
                (Some(prior_job_run_id), Some(next_step)) => Some(JobContinuation {
                    prior_job_run_id,
                    next_step,
                }),
                (None, None) => None,
                _ => {
                    return Err(Failure::Usage(
                        "both --prior-job-run and --next-step are required".into(),
                    ));
                }
            };
            let record = with_motion_lease!(server, session, lease, {
                let record = lease
                    .start_compiled_job_execution_with_trace(
                        &id,
                        session.options.expected_revisions.clone(),
                        continuation,
                        None,
                        purpose,
                    )
                    .await?
                    .wait()
                    .await?;
                require_completed_job_run(&record)?;
                Ok(record)
            })?;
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

async fn motion_lease(server: &RuaClient, session: &Session) -> Result<LeaseGuard, Failure> {
    let request = LeaseRequest::new(LeaseHolder::Agent, "hebbian-rua");
    Ok(if session.take_lease {
        server.take_lease(request).await?
    } else {
        server.acquire_lease(request).await?
    })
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
        } => {
            let mut request: Job = read_json(&input)?;
            for (arm, revision) in &session.options.expected_revisions {
                if request
                    .expected_revisions
                    .get(arm)
                    .is_some_and(|existing| existing != revision)
                {
                    return Err(Failure::Usage(format!(
                        "conflicting expected revisions for arm {arm}"
                    )));
                }
                request.expected_revisions.insert(arm.clone(), *revision);
            }
            let cameras = parse_camera_names(camera)?;
            let capture_requested = !cameras.is_empty();
            let record = with_motion_lease!(server, session, lease, {
                let record = lease
                    .start_job_execution_with(
                        request,
                        purpose,
                        hebbian_rua::JobSubmissionOptions {
                            capture_cameras: cameras,
                            ..Default::default()
                        },
                    )
                    .await?
                    .wait()
                    .await?;
                require_completed_job_run(&record)?;
                Ok(record)
            })?;
            if capture_requested {
                Ok(json!({"job_run_id": record.id, "result": record}))
            } else {
                json_value(&record)
            }
        }
        JobCommand::Cancel { id } => {
            let mut record = server.inspect_run(&id).await?;
            if matches!(record.phase, JobRunPhase::Running { .. }) {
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
        JobRunPhase::Running { .. } | JobRunPhase::Completed => Ok(()),
    }
}

async fn record(server: &RuaClient, command: RecordCommand) -> Result<Value, Failure> {
    match command {
        RecordCommand::Start => json_value(&json!({"name": server.start_recording().await?})),
        RecordCommand::Stop => {
            server.stop_recording().await?;
            json_value(&json!({"stopped": true}))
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
