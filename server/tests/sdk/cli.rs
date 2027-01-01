use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::OnceLock;
use std::time::Duration;

use hebbian_rua_controller::plant::NoPhysicsStandIn;
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

use super::simulated_server::{CONTROL_GROUP, REST, SIMULATED_ROBOT_ID, SimulatedServer};

struct TestServer(SimulatedServer);
impl std::ops::Deref for TestServer {
    type Target = SimulatedServer;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl TestServer {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_media(None).await
    }

    async fn with_media(address: std::net::SocketAddr) -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_media(Some(address)).await
    }

    async fn start_with_media(
        media_address: Option<std::net::SocketAddr>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        // WHY: Build the client before the simulated server's clock starts.
        let _ = cli_binary();
        SimulatedServer::start(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots"),
            &[CONTROL_GROUP],
            || NoPhysicsStandIn::at(REST.to_vec(), 0.02).with_gripper(0.0),
            axum::Router::new(),
            media_address,
        )
        .await
        .map(Self)
    }
}

struct Run {
    output: Output,
}

impl Run {
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stdout_json(&self) -> Value {
        serde_json::from_slice(&self.output.stdout).expect("stdout is one JSON value")
    }

    fn stderr_json(&self) -> Value {
        serde_json::from_slice(&self.output.stderr).expect("stderr is one JSON value")
    }
}

fn cli_binary() -> &'static Path {
    static CLI_BINARY: OnceLock<PathBuf> = OnceLock::new();
    CLI_BINARY.get_or_init(|| {
        if let Some(binary_path) = std::env::var_os("HEBBIAN_RUA_TEST_CLI") {
            return PathBuf::from(binary_path);
        }

        let build = std::process::Command::new(env!("CARGO"))
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
            .args([
                "build",
                "--locked",
                "--package",
                "hebbian-rua",
                "--bin",
                "rua",
                "--message-format=json-render-diagnostics",
            ])
            .stderr(std::process::Stdio::inherit())
            .output()
            .expect("Cargo builds the shipped CLI");
        assert!(build.status.success(), "CLI build failed");
        String::from_utf8(build.stdout)
            .expect("Cargo emits UTF-8 build messages")
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|message| {
                (message["reason"] == "compiler-artifact" && message["target"]["name"] == "rua")
                    .then(|| message["executable"].as_str().map(PathBuf::from))
                    .flatten()
            })
            .expect("Cargo reports the CLI executable")
    })
}

fn isolated_configuration() -> PathBuf {
    std::env::temp_dir().join(format!("rua-cli-tests-{}", std::process::id()))
}

async fn cli(server: &str, arguments: &[&str]) -> Run {
    cli_input(server, arguments, None).await
}

async fn cli_with_stdin(server: &str, arguments: &[&str], input: &str) -> Run {
    cli_input(server, arguments, Some(input)).await
}

async fn cli_input(server: &str, arguments: &[&str], input: Option<&str>) -> Run {
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new(cli_binary())
        .args(arguments)
        .args(["--api-url", server])
        .env("XDG_CONFIG_HOME", isolated_configuration())
        .env_remove("RUA_ROBOT")
        .env_remove("RUA_API_URL")
        .env_remove("RUA_API_TOKEN")
        .stdin(if input.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the binary runs");
    let interaction = async {
        if let Some(input) = input {
            let mut stdin = child.stdin.take().expect("the pipe opens");
            stdin
                .write_all(input.as_bytes())
                .await
                .expect("stdin accepts the batch");
            drop(stdin);
        }
        child.wait_with_output().await
    };
    let output = tokio::time::timeout(Duration::from_secs(60), interaction)
        .await
        .expect("the command finishes")
        .expect("the binary runs");
    Run { output }
}

#[tokio::test(flavor = "multi_thread")]
async fn output_is_compact_by_default_and_raw_keeps_si_records() -> TestResult {
    let server = TestServer::start().await?;
    let state = cli(&server.url, &["state"]).await;
    assert_eq!(state.code(), Some(0));
    let compact = state.stdout_json();
    let control_group = &compact["control_groups"][0];
    assert_eq!(control_group["control_group"], CONTROL_GROUP);
    assert_eq!(
        control_group["joint_names"].as_array().map(Vec::len),
        Some(5)
    );
    assert!(control_group["measured_joints_degrees"].is_array());
    assert!(control_group["tool"]["position_mm"].is_array());
    assert!(control_group.get("measured_joints").is_none());
    assert!(
        control_group.get("last_command").is_none(),
        "history is left out"
    );
    assert!(
        control_group["description"].is_string(),
        "frames stay in `state`"
    );
    assert!(
        control_group["tool"].get("model_points_mm").is_none(),
        "render geometry is left out"
    );
    assert!(
        control_group.get("commanded_joints_degrees").is_none(),
        "nulls are omitted"
    );

    let raw = cli(&server.url, &["state", "--raw"]).await.stdout_json();
    let control_group = &raw["control_groups"][0];
    assert!(control_group["measured_joints"].is_array());
    assert!(control_group["tool"]["position"].is_array());
    assert!(control_group["tool"]["model_points"].is_array());
    assert!(control_group["commanded_joints"].is_null());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn observation_and_compilation_workflows_use_server_state() -> TestResult {
    let server = TestServer::start().await?;
    let observation = cli(
        &server.url,
        &["observation", "--control-group", CONTROL_GROUP],
    )
    .await;
    assert_eq!(
        observation.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&observation.output.stderr)
    );
    assert_eq!(
        observation.stdout_json()["state"]["control_groups"][0]["control_group"],
        CONTROL_GROUP
    );

    let source_path =
        std::env::temp_dir().join(format!("rua-cli-sequence-{}.json", std::process::id()));
    let artifact_path =
        std::env::temp_dir().join(format!("rua-cli-artifact-{}.json", std::process::id()));
    std::fs::write(
        &source_path,
        format!(
            r#"{{"steps":[{{"control_groups":{{"{CONTROL_GROUP}":{{"goal":{{"joints_degrees":[0,-30,30,0,0]}}}}}}}}]}}"#
        ),
    )?;
    let compiled = cli(
        &server.url,
        &[
            "debug",
            "compilation",
            "compile",
            source_path.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(
        compiled.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&compiled.output.stderr)
    );
    let artifact = compiled.stdout_json();
    let id = artifact["compilation_id"].as_str().unwrap();
    std::fs::write(&artifact_path, &compiled.output.stdout)?;
    let inspected = cli(&server.url, &["debug", "compilation", "inspect", id]).await;
    assert_eq!(inspected.code(), Some(0));
    assert_eq!(inspected.stdout_json()["compilation_id"], id);
    let imported = cli(
        &server.url,
        &[
            "debug",
            "compilation",
            "import",
            artifact_path.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(
        imported.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&imported.output.stderr)
    );
    assert_eq!(
        cli(&server.url, &["enable", CONTROL_GROUP]).await.code(),
        Some(0)
    );
    let executed = cli(
        &server.url,
        &[
            "debug",
            "compilation",
            "run",
            id,
            "--purpose",
            "Verify compiled motion",
        ],
    )
    .await;
    assert_eq!(
        executed.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&executed.output.stderr)
    );
    let completed = executed.stdout_json();
    assert_eq!(completed["result"]["phase"]["state"], "completed");
    let prior_job_run = completed["job_run_id"].as_str().unwrap();
    verify_continuation_and_revision(&server, &source_path, prior_job_run).await?;
    std::fs::remove_file(source_path)?;
    std::fs::remove_file(artifact_path)?;
    Ok(())
}

async fn verify_continuation_and_revision(
    server: &TestServer,
    source_path: &Path,
    prior_job_run: &str,
) -> TestResult {
    std::fs::write(
        source_path,
        format!(
            r#"{{"steps":[{{"control_groups":{{"{CONTROL_GROUP}":{{"gripper_opening":0.5}}}}}}]}}"#
        ),
    )?;
    let revised = cli(
        &server.url,
        &[
            "debug",
            "compilation",
            "compile",
            source_path.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(
        revised.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&revised.output.stderr)
    );
    let revised_artifact = revised.stdout_json();
    let revised_id = revised_artifact["compilation_id"].as_str().unwrap();
    let continued = cli(
        &server.url,
        &[
            "debug",
            "compilation",
            "run",
            "--raw",
            revised_id,
            "--purpose",
            "Complete the remaining step",
            "--prior-job-run",
            prior_job_run,
        ],
    )
    .await;
    assert_eq!(
        continued.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&continued.output.stderr)
    );
    let continuation = continued.stdout_json();
    let result = &continuation["result"];
    assert_eq!(result["phase"]["state"], "completed");
    assert_eq!(result["continuation"]["prior_job_run_id"], prior_job_run);
    assert_eq!(result["continuation"]["parent_attempted_steps"], 1);
    assert_eq!(result["requested_steps"].as_array().unwrap().len(), 1);
    let state = cli(&server.url, &["state", "--raw"]).await.stdout_json();
    let different_revision = state["control_groups"][0]["revision"].as_u64().unwrap() + 1;
    let rejected_run = cli(
        &server.url,
        &[
            "job",
            "run",
            source_path.to_str().unwrap(),
            "--expected-revision",
            &format!("{CONTROL_GROUP}={different_revision}"),
            "--purpose",
            "Check the observation revision fence",
        ],
    )
    .await;
    assert_eq!(
        rejected_run.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&rejected_run.output.stderr)
    );
    assert!(
        rejected_run
            .stderr_json()
            .to_string()
            .contains("stale_revision")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn job_camera_history_is_saved_after_a_run() -> TestResult {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let server = TestServer::with_media(listener.local_addr()?).await?;
    let media = axum::Router::new().route(
        "/cameras/{name}",
        axum::routing::get(|| async {
            (
                [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
                "example frame",
            )
        }),
    );
    let media_task = tokio::spawn(async move { axum::serve(listener, media).await });
    let directory = std::env::temp_dir().join(format!("rua-cli-history-{}", std::process::id()));
    std::fs::create_dir_all(&directory)?;
    let source = directory.join("steps.json");
    std::fs::write(
        &source,
        format!(
            r#"{{"steps":[{{"control_groups":{{"{CONTROL_GROUP}":{{"gripper_opening":0.5}}}}}}]}}"#
        ),
    )?;
    assert_eq!(
        cli(&server.url, &["enable", CONTROL_GROUP]).await.code(),
        Some(0)
    );
    let run = cli(
        &server.url,
        &[
            "job",
            "run",
            source.to_str().unwrap(),
            "--purpose",
            "Capture motion evidence",
            "--camera",
            "front",
            "--robot",
            SIMULATED_ROBOT_ID,
        ],
    )
    .await;
    assert_eq!(
        run.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run.output.stderr)
    );
    let result = run.stdout_json();
    let id = result["job_run_id"].as_str().unwrap();
    let output = directory.join("images");
    let mut history = Value::Null;
    for _ in 0..50 {
        let fetched = cli(
            &server.url,
            &["job", "images", id, "--output", output.to_str().unwrap()],
        )
        .await;
        assert_eq!(
            fetched.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&fetched.output.stderr)
        );
        history = fetched.stdout_json();
        if !history.is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let images = history["images"].as_array().expect("retained history");
    let first_image = images.first().expect("at least one captured frame");
    assert_eq!(first_image["camera"], "front");
    assert_eq!(
        std::fs::read(first_image["path"].as_str().unwrap())?,
        b"example frame"
    );
    assert!(first_image["elapsed_seconds"].is_number());
    assert!(history["missed_samples"].is_number());
    std::fs::remove_dir_all(directory)?;
    media_task.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_job_preserves_its_reason_for_inspection() -> TestResult {
    let server = TestServer::start().await?;
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(
        file.path(),
        serde_json::json!({
            "steps": [{"control_groups": {CONTROL_GROUP: {"goal": {"joints_degrees": [10, -30, 30, 0, 0]}}}}]
        })
        .to_string(),
    )?;
    let run = cli(
        &server.url,
        &[
            "job",
            "run",
            "--raw",
            &file.path().to_string_lossy(),
            "--purpose",
            "Verify refusal reporting",
        ],
    )
    .await;
    assert_eq!(run.code(), Some(1));
    let error = run.stderr_json();
    let failure = &error["error"]["record"]["phase"]["failure"];
    assert_eq!(failure["reason"], "not_enabled", "{error}");
    let id = error["error"]["job_run_id"]
        .as_str()
        .expect("accepted job ID");
    let inspected = cli(&server.url, &["job", "inspect", id, "--raw"]).await;
    assert_eq!(inspected.code(), Some(0));
    assert_eq!(inspected.stdout_json()["phase"]["failure"], *failure);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn detached_motion_returns_while_the_job_is_active() -> TestResult {
    use hebbian_rua::contracts::{JobRun, JobRunPhase};

    let server = TestServer::start().await?;
    assert_eq!(
        cli(&server.url, &["enable", CONTROL_GROUP]).await.code(),
        Some(0)
    );
    let file =
        std::env::temp_dir().join(format!("hebbian-cli-detached-{}.json", std::process::id()));
    std::fs::write(
        &file,
        serde_json::json!({
            "steps": [{"control_groups": {CONTROL_GROUP: {
                "goal": {"joints_degrees": [57, -29, 29, 0, 0]},
                "max_joint_speed_degrees_per_second": 3
            }}}]
        })
        .to_string(),
    )?;
    // WHY: This target takes at least 19 seconds at the requested speed.
    let submitted = tokio::time::timeout(
        Duration::from_secs(5),
        cli(
            &server.url,
            &[
                "job",
                "run",
                &file.to_string_lossy(),
                "--purpose",
                "Verify detached execution",
                "--no-wait",
            ],
        ),
    )
    .await
    .expect("the CLI exits before the move can finish");
    std::fs::remove_file(file)?;
    assert_eq!(submitted.code(), Some(0));
    let identity = submitted.stdout_json();
    let job_run_id = identity["job_run_id"].as_str().expect("accepted job ID");
    let inspected = cli(&server.url, &["job", "inspect", job_run_id, "--raw"]).await;
    assert_eq!(inspected.code(), Some(0));
    let job: JobRun = serde_json::from_value(inspected.stdout_json())?;
    assert_eq!(job.id, job_run_id);
    assert_eq!(job.requested_steps.len(), 1);
    assert!(job.phase.is_active(), "{:?}", job.phase);

    let canceled = cli(&server.url, &["job", "cancel", job_run_id, "--raw"]).await;
    assert_eq!(canceled.code(), Some(0));
    let job: JobRun = serde_json::from_value(canceled.stdout_json())?;
    assert_eq!(job.id, job_run_id);
    assert!(matches!(job.phase, JobRunPhase::Canceled { .. }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn connecting_to_nothing_exits_3() {
    let run = cli("http://127.0.0.1:1", &["state"]).await;
    assert_eq!(run.code(), Some(3));
    assert_eq!(run.stderr_json()["error"]["kind"], "connection");
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_pose_prints_the_projected_pose() -> TestResult {
    let server = TestServer::start().await?;
    assert_eq!(
        cli(&server.url, &["enable", CONTROL_GROUP]).await.code(),
        Some(0)
    );
    let file = std::env::temp_dir().join(format!(
        "hebbian-cli-preview-pose-{}.json",
        std::process::id()
    ));
    std::fs::write(&file, serde_json::json!({"control_group": CONTROL_GROUP, "poses": [{
        "pose": {"position_mm": [200, 0, 100], "orientation": {"approach": "down", "jaw_yaw_degrees": 90}}
    }]}).to_string())?;
    let path = file.to_string_lossy();
    let preview_arguments = ["preview-pose", &path];
    let compact = cli(&server.url, &preview_arguments).await;
    assert_eq!(compact.code(), Some(0));
    let output = compact.stdout_json();
    let result = &output["results"][0]["answer"]["projection"];
    assert_eq!(result["outcome"]["kind"], "projected");
    assert!(result["outcome"]["pose"]["position_mm"].is_array());

    let raw_arguments = ["preview-pose", &path, "--raw"];
    let raw = cli(&server.url, &raw_arguments).await;
    assert_eq!(raw.code(), Some(0));
    let piped = cli_with_stdin(
        &server.url,
        &["preview-pose", "-"],
        &std::fs::read_to_string(&file)?,
    )
    .await;
    assert_eq!(
        piped.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&piped.output.stderr)
    );
    let without_timing = |stdout: &[u8]| {
        let mut parsed: Value = serde_json::from_slice(stdout).expect("preview output is JSON");
        for result in parsed["results"].as_array_mut().expect("results") {
            if let Some(projection) = result["answer"]["projection"].as_object_mut() {
                projection.remove("calculation_milliseconds");
            }
        }
        parsed
    };
    assert_eq!(
        without_timing(&piped.output.stdout),
        without_timing(&compact.output.stdout),
        "stdin and file input answer the same preview"
    );
    std::fs::remove_file(file)?;
    let yaw = raw.stdout_json()["results"][0]["answer"]["projection"]["requested"]["orientation"]["jaw_yaw_radians"]
        .as_f64()
        .expect("native preview includes the requested jaw yaw");
    assert!((yaw - std::f64::consts::FRAC_PI_2).abs() < 1e-9);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_poses_answers_every_pose_in_order() -> TestResult {
    let server = TestServer::start().await?;
    assert_eq!(
        cli(&server.url, &["enable", CONTROL_GROUP]).await.code(),
        Some(0)
    );
    let file = std::env::temp_dir().join(format!(
        "hebbian-cli-preview-poses-{}.json",
        std::process::id()
    ));
    std::fs::write(
        &file,
        serde_json::json!({"control_group": CONTROL_GROUP, "poses": [
            {"label": "near", "pose": {"position_mm": [200, 0, 100], "orientation": {"approach": [0, 0, -1], "jaw_yaw_degrees": 90}}},
            {"label": "far", "pose": {"position_mm": [3000, 3000, 3000]}}
        ]})
        .to_string(),
    )?;
    let run = cli(&server.url, &["preview-pose", &file.to_string_lossy()]).await;
    assert_eq!(
        run.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run.output.stderr)
    );
    let results = run.stdout_json();
    let labels: Vec<_> = results["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["label"].clone())
        .collect();
    assert_eq!(
        labels,
        [serde_json::json!("near"), serde_json::json!("far")]
    );
    std::fs::write(&file, serde_json::json!({"control_group": CONTROL_GROUP, "poses": [{"label": "native", "pose": {"position": [0.2, 0.0, 0.1]}}]}).to_string())?;
    let path = file.to_string_lossy();
    let rejected = cli(&server.url, &["preview-pose", &path]).await;
    assert_eq!(rejected.code(), Some(2));
    assert!(
        rejected.stderr_json()["error"]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("use explicit model units for position"))
    );
    let native = cli(&server.url, &["preview-pose", "--input-native", &path]).await;
    assert_eq!(native.code(), Some(0));
    assert_eq!(native.stdout_json()["results"][0]["label"], "native");

    for server_orientation in [
        serde_json::json!({"kind": "grasp", "approach": "down", "jaw_yaw_degrees": 90}),
        serde_json::json!({
            "kind": "grasp",
            "approach": "down",
            "jaw_yaw_radians": std::f64::consts::FRAC_PI_2,
            "jaw_yaw_degrees": 0
        }),
    ] {
        std::fs::write(
            &file,
            serde_json::json!({"control_group": CONTROL_GROUP, "poses": [{"pose": {
                "position": [0.2, 0.0, 0.1],
                "orientation": server_orientation
            }}]})
            .to_string(),
        )?;
        let rejected = cli(&server.url, &["preview-pose", "--input-native", &path]).await;
        assert_eq!(rejected.code(), Some(2));
        assert!(
            rejected.stderr_json()["error"]["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("jaw_yaw_degrees"))
        );
    }
    std::fs::remove_file(file)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timed_job_runs_from_a_model_unit_file() -> TestResult {
    let server = TestServer::start().await?;
    assert_eq!(
        cli(&server.url, &["enable", CONTROL_GROUP]).await.code(),
        Some(0)
    );
    let file = std::env::temp_dir().join(format!("hebbian-cli-job-{}.json", std::process::id()));
    std::fs::write(
        &file,
        serde_json::json!({"steps": [
            {"control_groups": {CONTROL_GROUP: {
                "waypoints": [{
                    "at": {"joints_degrees": [5.0, -30.0, 30.0, 0.0, 0.0]},
                    "at_seconds": 1.0
                }],
                "goal": {"joints_degrees": [10.0, -30.0, 30.0, 0.0, 0.0]},
                "at_seconds": 3.0
            }}},
            {"control_groups": {CONTROL_GROUP: {"goal": {"joints_degrees": [-10.0, -30.0, 30.0, 0.0, 0.0]}}}}
        ]})
        .to_string(),
    )?;
    let run = cli(
        &server.url,
        &[
            "job",
            "run",
            "--raw",
            &file.to_string_lossy(),
            "--purpose",
            "Verify raw motion units",
        ],
    )
    .await;
    assert_eq!(
        run.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run.output.stderr)
    );
    let record: hebbian_rua::contracts::JobRun = serde_json::from_value(run.stdout_json())?;
    assert_eq!(record.phase, hebbian_rua::contracts::JobRunPhase::Completed);
    let hebbian_rua::contracts::ControlGroupCommand::Move {
        at_seconds,
        waypoints,
        ..
    } = &record.requested_steps[0].control_groups[CONTROL_GROUP]
    else {
        panic!("expected a timed move");
    };
    assert_eq!(*at_seconds, Some(3.0));
    assert_eq!(waypoints[0].at_seconds, Some(1.0));
    let first_move = &record.steps[0][0].record;
    let hebbian_rua::contracts::CommandPhase::Finished { completion, .. } = &first_move.phase
    else {
        panic!("expected the timed move to finish");
    };
    assert!(completion.finished_unix_nano.0 - first_move.accepted_unix_nano.0 >= 2_900_000_000);
    std::fs::remove_file(file)?;
    Ok(())
}

fn installed_cli() -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    let install = tempfile::tempdir()?;
    let rua = install.path().join("rua");
    std::os::unix::fs::symlink(cli_binary(), &rua)?;
    Ok((install, rua))
}

fn account_api(
    workspace: &'static str,
    robot: &'static str,
    control_groups: serde_json::Value,
    redirected: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> axum::Router {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse, Redirect};
    use std::sync::atomic::Ordering;

    let reply = control_groups;
    let authorized = |headers: &HeaderMap| {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    axum::Router::new()
        .route(
            "/v1/workspaces/assignments",
            axum::routing::get(move |headers: HeaderMap| async move {
                match authorized(&headers).as_deref() {
                    Some("Bearer account-test-token") => axum::Json(serde_json::json!({
                        "workspaces": [{"workspace": {"id": workspace, "name": "Lab"}, "role": "member"}],
                        "control_groups": reply
                    }))
                    .into_response(),
                    Some("Bearer account-redirect-test") => {
                        Redirect::temporary("/destination").into_response()
                    }
                    _ => StatusCode::UNAUTHORIZED.into_response(),
                }
            }),
        )
        .route(
            "/v1/robots",
            axum::routing::get(move |headers: HeaderMap| async move {
                if authorized(&headers).as_deref() == Some("Bearer account-test-token") {
                    axum::Json(serde_json::json!([{
                        "id": robot, "workspace_id": workspace, "alias": "bench",
                        "location_name": null, "control_groups": [], "cameras": null,
                        "readiness": "offline", "reservation": "unknown", "can_control": true
                    }]))
                    .into_response()
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }),
        )
        .route(
            "/destination",
            axum::routing::get(move || async move {
                redirected.store(true, Ordering::Release);
                axum::Json(serde_json::json!({ "control_groups": [] }))
            }),
        )
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_cli_discovers_assigned_control_groups_and_keeps_credentials_on_origin()
-> TestResult {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (install, rua) = installed_cli()?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let redirect_followed = Arc::new(AtomicBool::new(false));
    let redirected = Arc::clone(&redirect_followed);
    let workspace = "5cff7626-815b-41f8-9720-bc8045913d13";
    let robot = "6d000000-0000-4000-8000-000000000001";
    let expected = serde_json::json!([{
        "id": "left",
        "name": "Left SO-101",
        "workspace_id": workspace,
        "robot_id": robot,
    }]);
    let router = account_api(workspace, robot, expected.clone(), redirected);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    let run = |subcommand: &str, api: &str, bearer: &str| {
        let mut command = tokio::process::Command::new(&rua);
        command
            .args(["control-groups", subcommand, "--api-url", api])
            .env("RUA_API_TOKEN", bearer)
            .env("XDG_CONFIG_HOME", install.path().join("rua-config"))
            .env_remove("RUA_ROBOT")
            .current_dir(install.path())
            .kill_on_drop(true);
        async move {
            Run {
                output: tokio::time::timeout(Duration::from_secs(15), command.output())
                    .await
                    .expect("the CLI command finishes")
                    .expect("the installed binary runs"),
            }
        }
    };

    let listed = run("list", &origin, "account-test-token").await;
    assert_eq!(listed.code(), Some(0), "{:?}", listed.output);
    assert_eq!(listed.stdout_json(), expected);

    let robots = run("robots", &origin, "account-test-token").await;
    assert_eq!(robots.code(), Some(0), "{:?}", robots.output);
    assert_eq!(robots.stdout_json()[0]["alias"], "bench");

    let refused = run("list", &origin, "invalid-account").await;
    assert_eq!(refused.code(), Some(1));
    assert_eq!(refused.stderr_json()["error"]["status"], 401);

    let cleartext = run("list", "http://example.invalid", "account-test-token").await;
    assert_eq!(cleartext.code(), Some(3));
    assert!(
        cleartext.stderr_json()["error"]["detail"]
            .as_str()
            .expect("configuration error detail")
            .contains("HTTPS or loopback")
    );

    let redirected = run("list", &origin, "account-redirect-test").await;
    assert_eq!(redirected.code(), Some(3));
    assert!(!redirect_followed.load(Ordering::Acquire));
    server.abort();
    Ok(())
}

fn write_expired_saved_session(
    installation: &std::path::Path,
    origin: &str,
) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let directory = installation.join("rua-config").join("rua");
    std::fs::create_dir_all(&directory)?;
    let session_path = directory.join("cloud-session.json");
    let session_file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&session_path)?;
    serde_json::to_writer(
        session_file,
        &serde_json::json!({
            "api_origin": origin,
            "auth_origin": origin,
            "client_id": "test-cli",
            "access_token": "expired-test-access",
            "refresh_token": "test-refresh",
            "expires_at": 0,
        }),
    )?;
    Ok(session_path)
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_cli_refreshes_an_expired_session_once_for_concurrent_commands() -> TestResult {
    use axum::extract::Form;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (install, rua) = installed_cli()?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let origin = format!("http://{address}/");
    let session_path = write_expired_saved_session(install.path(), &origin)?;
    let used_refresh = Arc::new(AtomicBool::new(false));
    let refresh = Arc::clone(&used_refresh);
    let profile = serde_json::json!({
        "apiUrl": origin,
        "clientId": "test-cli",
        "oauth": {
            "authorizationEndpoint": format!("{origin}authorize"),
            "tokenEndpoint": format!("{origin}exchange")
        }
    });
    let routes = axum::Router::new()
        .route("/rua-cloud.json", axum::routing::get(move || async move { axum::Json(profile) }))
        .route(
            "/exchange",
            axum::routing::post(
                move |Form(fields): Form<std::collections::HashMap<String, String>>| async move {
                    if fields.get("grant_type").map(String::as_str) != Some("refresh_token")
                        || fields.get("refresh_token").map(String::as_str) != Some("test-refresh")
                        || refresh.swap(true, Ordering::AcqRel)
                    {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    axum::Json(serde_json::json!({
                        "access_token": "current-test-access",
                        "refresh_token": "rotated-test-refresh",
                        "token_type": "bearer",
                        "expires_in": 3600,
                    }))
                    .into_response()
                },
            ),
        )
        .route(
            "/v1/workspaces/assignments",
            axum::routing::get(|headers: HeaderMap| async move {
                if headers
                    .get(header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer current-test-access")
                {
                    axum::Json(serde_json::json!({"workspaces": [{
                        "workspace": {"id": "5cff7626-815b-41f8-9720-bc8045913d13", "name": "Lab"},
                        "role": "member"
                    }], "control_groups": [{"id":"arm","name":"Test control group","workspace_id":"5cff7626-815b-41f8-9720-bc8045913d13","robot_id":null}]}))
                    .into_response()
                } else if headers.contains_key(header::AUTHORIZATION) {
                    StatusCode::FORBIDDEN.into_response()
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });

    let run = |arguments: &[&str]| {
        let mut command = tokio::process::Command::new(&rua);
        command
            .args(arguments)
            .env("XDG_CONFIG_HOME", install.path().join("rua-config"))
            .env_remove("RUA_API_TOKEN")
            .env_remove("RUA_API_URL")
            .env_remove("RUA_ROBOT")
            .kill_on_drop(true);
        async move {
            Run {
                output: tokio::time::timeout(Duration::from_secs(15), command.output())
                    .await
                    .expect("the CLI command finishes")
                    .expect("the installed binary runs"),
            }
        }
    };
    // INVARIANT: A different loopback origin may accept anonymous requests. It must never
    // receive or refresh credentials for the saved origin.
    let wrong_origin = format!("http://localhost:{}/", address.port());
    let anonymous = run(&["control-groups", "list", "--api-url", &wrong_origin]).await;
    assert_eq!(anonymous.code(), Some(1), "{:?}", anonymous.output);
    assert_eq!(anonymous.stderr_json()["error"]["status"], 401);
    assert!(!used_refresh.load(Ordering::Acquire));
    let (first, second) = tokio::join!(
        run(&["control-groups", "list"]),
        run(&["control-groups", "list"])
    );
    for result in [first, second] {
        assert_eq!(result.code(), Some(0), "{:?}", result.output);
        assert_eq!(result.stdout_json()[0]["id"], "arm");
    }
    assert!(used_refresh.load(Ordering::Acquire));
    assert_eq!(run(&["auth", "logout"]).await.code(), Some(0));
    assert!(!session_path.exists());
    assert_eq!(run(&["control-groups", "list"]).await.code(), Some(3));
    server.abort();
    Ok(())
}
fn write_saved_session(
    installation: &std::path::Path,
    api_origin: &str,
    discovery_origin: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let session_directory = installation.join("rua-config").join("rua");
    std::fs::create_dir_all(&session_directory)?;
    let session_file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(session_directory.join("cloud-session.json"))?;
    serde_json::to_writer(
        session_file,
        &serde_json::json!({
            "api_origin": api_origin,
            "discovery_origin": discovery_origin,
            "auth_origin": api_origin,
            "client_id": uuid::Uuid::new_v4(),
            "access_token": "account-test-token",
            "refresh_token": "test-refresh",
            "expires_at": 4_000_000_000_u64,
        }),
    )?;
    Ok(())
}

fn bearer_probe(
    path: &str,
    saw_token: std::sync::Arc<std::sync::atomic::AtomicBool>,
    success: Option<serde_json::Value>,
) -> axum::Router {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    use std::sync::atomic::Ordering;

    let path = path.to_owned();
    axum::Router::new().route(
        &path,
        axum::routing::get(move |headers: HeaderMap| {
            let saw_token = std::sync::Arc::clone(&saw_token);
            let success = success.clone();
            async move {
                if headers
                    .get(header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer account-test-token")
                {
                    saw_token.store(true, Ordering::Release);
                    if let Some(body) = success {
                        return axum::Json(body).into_response();
                    }
                }
                StatusCode::UNAUTHORIZED.into_response()
            }
        }),
    )
}

async fn run_signed_in_cli(
    rua: &std::path::Path,
    install: &std::path::Path,
    arguments: &[&str],
) -> Run {
    let mut command = tokio::process::Command::new(rua);
    command
        .args(arguments)
        .env("XDG_CONFIG_HOME", install.join("rua-config"))
        .env_remove("RUA_API_TOKEN")
        .env_remove("RUA_API_URL")
        .env_remove("RUA_ROBOT")
        .kill_on_drop(true);
    Run {
        output: tokio::time::timeout(Duration::from_secs(15), command.output())
            .await
            .expect("the CLI command finishes")
            .expect("the installed binary runs"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_cli_uses_the_sign_in_origin_only_for_account_commands() -> TestResult {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (install, rua) = installed_cli()?;
    let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dashboard_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let api_origin = format!("http://{}/", api_listener.local_addr()?);
    let dashboard_origin = format!("http://{}/", dashboard_listener.local_addr()?);
    write_saved_session(install.path(), &api_origin, &dashboard_origin)?;

    let api_saw_token = Arc::new(AtomicBool::new(false));
    let api = bearer_probe(
        "/v1/account",
        Arc::clone(&api_saw_token),
        Some(serde_json::json!({
            "method": "session", "issuer": "test", "subject": "operator",
            "expires_at": 4_000_000_000_u64,
        })),
    );
    let dashboard_saw_token = Arc::new(AtomicBool::new(false));
    let dashboard = bearer_probe(
        "/v1/workspaces/assignments",
        Arc::clone(&dashboard_saw_token),
        None,
    );
    let api_server = tokio::spawn(async move { axum::serve(api_listener, api).await });
    let dashboard_server =
        tokio::spawn(async move { axum::serve(dashboard_listener, dashboard).await });

    let status = run_signed_in_cli(
        &rua,
        install.path(),
        &["auth", "status", "--api-url", &dashboard_origin],
    )
    .await;
    assert_eq!(status.code(), Some(0), "{:?}", status.output);
    assert_eq!(status.stdout_json()["api_url"], api_origin);
    assert!(
        api_saw_token.load(Ordering::Acquire),
        "the account command reached the signed-in API with its token"
    );

    let robot_command = run_signed_in_cli(
        &rua,
        install.path(),
        &["control-groups", "list", "--api-url", &dashboard_origin],
    )
    .await;
    assert_eq!(robot_command.code(), Some(1), "{:?}", robot_command.output);
    assert_eq!(
        robot_command.stderr_json()["error"]["status"],
        401,
        "the request reaches the dashboard anonymously: {:?}",
        robot_command.output
    );
    assert!(
        !dashboard_saw_token.load(Ordering::Acquire),
        "a robot command must not spend the sign-in on the discovery origin"
    );
    api_server.abort();
    dashboard_server.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_key_cli_retains_non_json_http_failure_status() -> TestResult {
    let (_install, rua) = installed_cli()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let router = axum::Router::new().route(
        "/v1/account/api-tokens",
        axum::routing::get(|| async {
            (
                axum::http::StatusCode::BAD_GATEWAY,
                axum::response::Html("<html>Service unavailable</html>"),
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(rua)
            .args(["auth", "keys", "list", "--api-url", &origin])
            .env("RUA_API_TOKEN", "account-test-token")
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    let result = Run { output };
    assert_eq!(result.code(), Some(1), "{:?}", result.output);
    assert_eq!(result.stderr_json()["error"]["status"], 502);
    server.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn traces_pull_same_named_files_by_id_and_without_a_selection() -> TestResult {
    use std::collections::BTreeSet;
    use std::io::Read;

    let _ = cli_binary();
    let scratch = tempfile::tempdir()?;
    let trace_name = "shared.jsonl";
    let traces = [
        ("left", "{\"arm\":\"left\"}\n"),
        ("right", "{\"arm\":\"right\"}\n"),
    ];
    let server = SimulatedServer::start(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots"),
        &traces.map(|(control_group, _)| control_group),
        || NoPhysicsStandIn::at(REST.to_vec(), 0.02).with_gripper(0.0),
        axum::Router::new(),
        None,
    )
    .await?;
    for (control_group, payload) in traces {
        let directory = server.trace_directory.join(control_group);
        std::fs::create_dir_all(&directory)?;
        std::fs::write(directory.join(trace_name), payload)?;
    }

    let listing = cli(&server.url, &["debug", "traces", "list"]).await;
    assert_eq!(listing.code(), Some(0), "{:?}", listing.output);
    let listed: Vec<hebbian_rua::contracts::TraceFile> =
        serde_json::from_slice(&listing.output.stdout)?;
    let trace_ids: Vec<_> = listed
        .iter()
        .filter(|trace| trace.name == trace_name)
        .map(|trace| trace.id.as_str())
        .collect();
    assert_eq!(trace_ids.len(), 2);
    assert_ne!(trace_ids[0], trace_ids[1]);

    for (mode, selection) in [("explicit", trace_ids.as_slice()), ("all", &[])] {
        let destination = scratch.path().join(mode);
        let mut arguments = vec!["debug", "traces", "pull"];
        arguments.extend_from_slice(selection);
        arguments.extend(["--output", destination.to_str().unwrap()]);
        let pull = cli(&server.url, &arguments).await;
        assert_eq!(pull.code(), Some(0), "{:?}", pull.output);
        let reported: Vec<PathBuf> = serde_json::from_slice(&pull.output.stdout)?;
        let expected: BTreeSet<_> = listed
            .iter()
            .filter(|trace| selection.is_empty() || selection.contains(&trace.id.as_str()))
            .map(|trace| {
                let suffix = if std::path::Path::new(&trace.name)
                    .extension()
                    .is_some_and(|extension| extension == "mcap")
                {
                    "mcap"
                } else {
                    "jsonl.gz"
                };
                destination.join(format!("{}.{suffix}", trace.id))
            })
            .collect();
        assert_eq!(reported.len(), expected.len());
        assert_eq!(reported.into_iter().collect::<BTreeSet<_>>(), expected);
        let mut payloads = BTreeSet::new();
        for trace_id in &trace_ids {
            let path = destination.join(format!("{trace_id}.jsonl.gz"));
            let mut payload = String::new();
            flate2::read::GzDecoder::new(std::fs::File::open(path)?)
                .read_to_string(&mut payload)?;
            payloads.insert(payload);
        }
        assert_eq!(
            payloads,
            traces
                .into_iter()
                .map(|(_, payload)| payload.to_owned())
                .collect()
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn interactive_job_finishes_at_end_of_input_and_releases_the_control_group() -> TestResult {
    let server = TestServer::start().await?;
    assert_eq!(
        cli(&server.url, &["enable", CONTROL_GROUP]).await.code(),
        Some(0)
    );
    let run = cli(
        &server.url,
        &[
            "job",
            "run",
            "--interactive",
            "--control-group",
            CONTROL_GROUP,
            "--raw",
        ],
    )
    .await;
    assert_eq!(run.code(), Some(0), "{:?}", run.output);
    let record = run.stdout_json();
    assert_eq!(record["phase"]["state"], "completed");
    let client = server.connect().await?;
    let revision = client.state().await?.control_groups[0].revision;
    client
        .start_interactive_job(CONTROL_GROUP, revision, None)
        .await?
        .finish()
        .await?;
    Ok(())
}
