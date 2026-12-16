#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "This integration-test target may abort on failed setup or unexpected outcomes."
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use hebbian_contracts::RecordingStatus;
use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::control_loop::run;
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_controller::plant::{
    Feedback, NoPhysicsStandIn, Plant, PlantWritePermit, RecoveryObservation,
};
use hebbian_rua_core::server_api::HttpServer;
use hebbian_rua_server::web::{self, WebSettings};
use serde_json::{Value, json};

const CONFIG: &str = include_str!("../../../server-core/tests/support/two_joint_config.json");

struct FailingPlant {
    inner: NoPhysicsStandIn,
    failed: Arc<AtomicBool>,
    bus_down: Arc<AtomicBool>,
    torque_off: Arc<AtomicBool>,
    recovery_enables: Arc<AtomicU32>,
    releases: Arc<AtomicU32>,
}

impl Plant for FailingPlant {
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        anyhow::ensure!(!self.failed.load(Ordering::Relaxed), "bus unavailable");
        anyhow::ensure!(!self.bus_down.load(Ordering::Relaxed), "bus unavailable");
        self.inner.read_feedback_into(feedback)
    }

    fn heartbeat(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.failed.load(Ordering::Relaxed), "guard unavailable");
        Ok(())
    }

    fn observe_recovery(&mut self) -> anyhow::Result<RecoveryObservation> {
        Ok(RecoveryObservation {
            feedback: self.read_feedback()?,
            motor_torque: vec![(1, true), (2, !self.torque_off.load(Ordering::Relaxed))],
            health_issue: None,
        })
    }

    fn hold_recovery(&mut self, _permit: &PlantWritePermit) -> anyhow::Result<RecoveryObservation> {
        let observation = self.observe_recovery()?;
        anyhow::ensure!(
            observation.motor_torque.iter().all(|(_, enabled)| *enabled),
            "torque off"
        );
        Ok(observation)
    }

    fn enable_recovery(
        &mut self,
        _permit: &PlantWritePermit,
        _drift_limit_radians: f64,
    ) -> anyhow::Result<RecoveryObservation> {
        self.recovery_enables.fetch_add(1, Ordering::Relaxed);
        self.torque_off.store(false, Ordering::Relaxed);
        self.observe_recovery()
    }

    fn command(
        &mut self,
        permit: &PlantWritePermit,
        positions: &[f64],
        seconds: f64,
    ) -> anyhow::Result<()> {
        self.inner.command(permit, positions, seconds)
    }

    fn command_gripper(&mut self, permit: &PlantWritePermit, angle: f64) -> anyhow::Result<()> {
        self.inner.command_gripper(permit, angle)
    }

    fn preflight(&mut self) -> anyhow::Result<()> {
        self.inner.preflight()
    }

    fn enable(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.inner.enable(permit)
    }

    fn release(&mut self, permit: &PlantWritePermit) -> anyhow::Result<()> {
        self.releases.fetch_add(1, Ordering::Relaxed);
        self.inner.release(permit)
    }
}

fn request(address: SocketAddr, method: &str, path: &str, body: Option<&Value>) -> (u16, String) {
    static HTTP_RUNTIME_AND_CLIENT: OnceLock<(tokio::runtime::Runtime, reqwest::Client)> =
        OnceLock::new();
    let (runtime, client) = HTTP_RUNTIME_AND_CLIENT.get_or_init(|| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        (runtime, client)
    });
    runtime.block_on(async {
        let mut request = client.request(
            reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
            format!("http://{address}{path}"),
        );
        if let Some(body) = body {
            request = request.json(body);
        }
        // WHY: Read the framed HTTP body, rather than waiting for TCP EOF: macOS
        // can report a reset after a complete response closes the connection.
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.text().await.unwrap())
    })
}

fn get(address: SocketAddr, path: &str) -> (u16, String) {
    request(address, "GET", path, None)
}

fn get_json(address: SocketAddr, path: &str) -> Value {
    let (status, body) = get(address, path);
    assert_eq!(status, 200, "{path}: {body}");
    serde_json::from_str(&body).unwrap()
}

fn post_json(address: SocketAddr, path: &str, body: &Value) -> (u16, Value) {
    let (status, text) = request(address, "POST", path, Some(body));
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn scratch_directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("hebbian-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn media_executable(directory: &Path) -> PathBuf {
    let path = directory.join("hebbian-rua-media");
    std::fs::write(&path, include_str!("../fixtures/offline-recorder.sh")).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

fn wait_for_arm(address: SocketAddr, condition: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let arm = get_json(address, "/state")["arms"][0].clone();
        if condition(&arm) {
            return arm;
        }
        assert!(Instant::now() < deadline, "arm did not transition: {arm}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn has_interlock(arm: &Value, kind: &str) -> bool {
    arm["interlocks"]
        .as_array()
        .is_some_and(|interlocks| interlocks.iter().any(|interlock| interlock["kind"] == kind))
}

fn no_interlocks(arm: &Value) -> bool {
    arm["interlocks"].as_array().is_some_and(Vec::is_empty)
}

fn submit_command(address: SocketAddr, command: &Value, expected_revision: Option<u64>) -> Value {
    let instance = get_json(address, "/instance");
    let operation_id = uuid::Uuid::new_v4().to_string();
    let (status, mut answer) = post_json(
        address,
        "/commands",
        &json!({
            "operation_id": operation_id,
            "server_instance_id": instance["id"],
            "arm": "arm", "command": command,
            "expected_revision": expected_revision
        }),
    );
    assert_eq!(status, 200, "{answer}");
    answer["operation_id"] = json!(operation_id);
    answer
}

#[test]
#[allow(clippy::too_many_lines)]
fn server_control_and_recording_never_wait_on_an_unreachable_livekit() {
    let mut config = ControllerConfig::parse(CONFIG).unwrap().into_input();
    config.urdf = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../server-core/tests/support/two_joint.urdf"
    )
    .into();
    config.tool_link = Some("lower".into());
    config.trace_directory = std::env::temp_dir()
        .join("hebbian-rua-server-test-traces")
        .to_string_lossy()
        .into_owned();
    let config = ControllerConfig::try_from(config).unwrap();
    let authority = Arc::new(MotionAuthority::new());
    let (link, link_endpoint) = Link::new(&config, Arc::clone(&authority)).unwrap();
    let mut link_endpoint = Some(link_endpoint);
    let scratch = scratch_directory("server");
    let media_status = hebbian_rua_server::media_status::MediaStatus::default();
    let settings = WebSettings {
        local_cameras_only: false,
        camera_publish_issuer: hebbian_rua_server::web::CameraPublishIssuerPolicy::AllowLocal,
        recordings_directory: scratch.join("recordings"),
        recording_archive: None,
        enable_recording: true,
        media_address: Some("127.0.0.1:8784".parse().unwrap()),
        disable_camera_forwarding: false,
        media_executable: media_executable(&scratch),
        room: Some("server-test".into()),
        shared_cameras: std::collections::BTreeMap::new(),
        phone_page_url: web::DEFAULT_PHONE_PAGE_URL.into(),
        media_status: media_status.clone(),
    };
    let mut mounted = None;
    let live_run = std::sync::Arc::new(hebbian_rua_server::run_telemetry::LiveRunStore::default());
    let server = HttpServer::start(
        "127.0.0.1:0",
        Vec::new(),
        live_run.clone(),
        Arc::default(),
        |runtime, bound| {
            let capabilities = web::MediaCapabilities::LiveKit {
                credentials: server_access::Credentials::from_values([
                    Some("wss://10.255.255.1:7880".into()),
                    Some("devkey".into()),
                    Some("a-secret-of-at-least-thirty-two-bytes".into()),
                ])?,
                recording: true,
            };
            let (routes, opened) = web::mount(runtime, bound, settings, capabilities, || true);
            mounted = Some(opened);
            Ok(routes.merge(hebbian_rua_server::run_telemetry::routes(live_run)))
        },
    )
    .unwrap();
    let mounted = mounted.unwrap();
    let recording = mounted.recording.clone();
    server
        .scope()
        .attach_agent_task_observer(move |task_id, activity| {
            let recording = recording.clone();
            async move { recording.agent_task_activity(&task_id, activity).await }
        });
    let recording = mounted.recording.clone();
    server
        .job_runtime()
        .attach_job_history(
            &scratch.join("history.sqlite3"),
            hebbian_rua_core::runtime::HistorySources {
                active_recording: Arc::new(move || recording.active_recording()),
                current_robot: Arc::new(|| None),
            },
        )
        .unwrap();
    let arms = BTreeMap::from([("arm".to_owned(), link.handle())]);
    mounted.attach_arms(&arms);
    server.job_runtime().attach_arms(arms, authority);
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let loop_shutdown_requested = Arc::clone(&shutdown_requested);
    let plant_failed = Arc::new(AtomicBool::new(false));
    let loop_plant_failed = Arc::clone(&plant_failed);
    let bus_down = Arc::new(AtomicBool::new(false));
    let torque_off = Arc::new(AtomicBool::new(false));
    let recovery_enables = Arc::new(AtomicU32::new(0));
    let releases = Arc::new(AtomicU32::new(0));
    let loop_bus_down = Arc::clone(&bus_down);
    let loop_torque_off = Arc::clone(&torque_off);
    let loop_recovery_enables = Arc::clone(&recovery_enables);
    let loop_releases = Arc::clone(&releases);
    let loop_thread = std::thread::spawn(move || {
        let mut plant = FailingPlant {
            inner: NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
            failed: loop_plant_failed,
            bus_down: loop_bus_down,
            torque_off: loop_torque_off,
            recovery_enables: loop_recovery_enables,
            releases: loop_releases,
        };
        run(
            &mut plant,
            &mut link_endpoint,
            &config,
            Some(Duration::from_secs(20)),
            &loop_shutdown_requested,
        );
        link.close();
    });
    let address = server.local_address();
    let started = Instant::now();

    assert_eq!(get(address, "/viewer/").0, 404);
    assert_eq!(get(address, "/viewer/api/recordings").0, 404);
    assert_eq!(get(address, "/").0, 404);
    assert_eq!(get_json(address, "/recording/enabled"), json!(true));
    assert_eq!(
        get_json(address, "/capabilities"),
        json!({"remote_cameras": true, "recording": true}),
    );
    assert_eq!(get_json(address, "/recordings")["recordings"], json!([]));

    let media = get_json(address, "/media/status");
    assert_eq!(media["cameras"], json!({}));
    assert_eq!(media["service"]["state"], "unavailable");

    // WHY: Tokens and phone invites are signed here, with no call to LiveKit.
    let access = get_json(address, "/media/access-token");
    assert_eq!(access["server_url"], "wss://10.255.255.1:7880");
    assert!(
        access["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
    );
    let (status, invite) = post_json(
        address,
        "/media/phone-invites",
        &json!({"label": "table_left"}),
    );
    assert_eq!(status, 200, "{invite}");
    assert_eq!(invite["camera_name"], "phone_table_left");
    assert!(invite["url"].as_str().is_some_and(|url| {
        url.starts_with("https://hebbian-robotics.github.io/livekit-cameras/#")
    }));
    let (status, refusal) = post_json(
        address,
        "/media/phone-invites",
        &json!({"label": "Not A Name"}),
    );
    assert_eq!(status, 400, "{refusal}");
    assert!(refusal["detail"].is_string());

    // WHY: The room announcement goes to an address that never answers, off the request path.
    let (status, recording) = std::thread::scope(|scope| {
        let ensure = || post_json(address, "/recording/ensure", &json!({}));
        let other_caller = scope.spawn(ensure);
        let response = ensure();
        assert_eq!(other_caller.join().unwrap(), response);
        response
    });
    assert_eq!(status, 200, "{recording}");
    assert!(recording.is_string());
    assert_eq!(post_json(address, "/recording/start", &json!({})).0, 409);

    let (status, state) = get(address, "/state");
    assert_eq!(status, 200);
    assert!(state.contains("\"arms\""), "{state}");
    for event in [
        json!({"type": "run_started", "task": "stack"}),
        json!({"type": "notes_update", "notes": ["red first"]}),
    ] {
        assert_eq!(post_json(address, "/run/events", &event).0, 204);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let kept = loop {
        let live = get_json(address, "/run");
        if live["memory"]["notes"][0] == "red first" {
            break live;
        }
        assert!(Instant::now() < deadline, "the run was not kept: {live}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(kept["memory"]["task"], "stack");
    let enabled = submit_command(address, &json!({"kind": "enable"}), None);
    assert_eq!(enabled["status"], "accepted", "{enabled}");
    loop {
        let state = get_json(address, "/state");
        if state["arms"][0]["mode"] == "holding" {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "arm did not hold: {state}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let arm = wait_for_arm(address, no_interlocks);
    assert_eq!(arm["revision"], 0);

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a request waited on the network"
    );
    assert_eq!(get_json(address, "/recordings")["active"], recording);
    assert_eq!(
        post_json(address, "/recording/stop?name=previous", &json!({})).0,
        200
    );
    assert_eq!(
        get_json(address, "/recording/status"),
        json!({"state":"recording","name":recording})
    );
    let (status, stopped) = post_json(address, "/recording/stop", &json!({}));
    assert_eq!(status, 200, "{stopped}");
    let status = serde_json::from_value(get_json(address, "/recording/status")).unwrap();
    assert!(matches!(status, RecordingStatus::Finished { name, .. } if name == recording));

    let post_task_event = |task_id: &str, event: Value| {
        post_json(
            address,
            "/history/events",
            &json!({
                "event_id": uuid::Uuid::new_v4(),
                "task_id": task_id,
                "occurred_unix_nano": "1",
                "event": event,
            }),
        )
    };
    let start_task = json!({"kind": "task_started", "description": "Inspect", "record": true});
    assert_eq!(
        post_task_event("inspection-42", start_task.clone()),
        (200, json!({"recording_warning": null}))
    );
    let other_start = json!({
        "event_id": uuid::Uuid::new_v4(),
        "task_id": "other-inspection",
        "occurred_unix_nano": "1",
        "event": start_task,
    });
    let (status, receipt) = post_json(address, "/history/events", &other_start);
    assert_eq!(status, 200);
    assert!(receipt["recording_warning"].is_string(), "{receipt}");
    assert_eq!(
        post_json(address, "/history/events", &other_start),
        (status, receipt)
    );
    let recording = get_json(address, "/recordings")["active"].clone();
    assert!(recording.is_string());
    let finished_task = json!({"kind": "task_finished", "outcome": "abandoned"});
    assert_eq!(
        post_task_event("other-inspection", finished_task.clone()).0,
        200
    );
    assert_eq!(get_json(address, "/recordings")["active"], recording);
    let request_id = uuid::Uuid::new_v4();
    let instance = get_json(address, "/instance");
    let (status, accepted) = post_json(
        address,
        "/job-runs",
        &json!({
            "request_id": request_id, "server_instance_id": instance["id"],
            "purpose": "Interrupt a recording job with controller loss",
            "program": {"kind": "source", "job": {"steps": [{"arms": {"arm": {
                "kind": "move",
                "goal": {"kind":"joints", "joints":[1.5,-1.5]},
                "max_joint_speed":0.2
            }}}]}}
        }),
    );
    assert_eq!(status, 200, "{accepted}");
    wait_for_arm(address, |arm| arm["mode"] == "moving");
    let revision_before_disconnect = get_json(address, "/state")["arms"][0]["revision"]
        .as_u64()
        .unwrap();
    bus_down.store(true, Ordering::Relaxed);
    let arm = wait_for_arm(address, |arm| has_interlock(arm, "arm_disconnected"));
    assert_eq!(
        arm["revision"].as_u64(),
        Some(revision_before_disconnect + 1)
    );
    let run = get_json(address, &format!("/job-runs/{request_id}/completion"));
    assert_eq!(run["phase"]["state"], "stopped", "{run}");
    let refused = submit_command(address, &json!({"kind":"enable"}), None);
    assert_eq!(refused["status"], "refused", "{refused}");
    assert_eq!(get_json(address, "/recordings")["active"], recording);
    bus_down.store(false, Ordering::Relaxed);
    wait_for_arm(address, no_interlocks);
    assert_eq!(releases.load(Ordering::Relaxed), 0);
    assert_eq!(recovery_enables.load(Ordering::Relaxed), 0);
    assert_eq!(get_json(address, "/recordings")["active"], recording);

    bus_down.store(true, Ordering::Relaxed);
    wait_for_arm(address, |arm| has_interlock(arm, "arm_disconnected"));
    torque_off.store(true, Ordering::Relaxed);
    bus_down.store(false, Ordering::Relaxed);
    // WHY: Recovery approval is raised before the disconnect interlock is cleared.
    wait_for_arm(address, |arm| {
        !has_interlock(arm, "arm_disconnected")
            && arm["interlocks"].as_array().is_some_and(|interlocks| {
                interlocks.iter().any(|interlock| {
                    interlock["kind"] == "recovery_approval_required"
                        && interlock["motors"] == json!(["2"])
                })
            })
    });
    assert_eq!(recovery_enables.load(Ordering::Relaxed), 0);
    let approved = submit_command(address, &json!({"kind":"approve_recovery"}), None);
    assert_eq!(approved["status"], "accepted", "{approved}");
    wait_for_arm(address, no_interlocks);
    assert_eq!(recovery_enables.load(Ordering::Relaxed), 1);
    assert_eq!(releases.load(Ordering::Relaxed), 0);

    plant_failed.store(true, Ordering::Relaxed);
    wait_for_arm(address, |arm| arm["mode"] == "faulted");
    plant_failed.store(false, Ordering::Relaxed);
    assert_eq!(get_json(address, "/recordings")["active"], recording);
    assert_eq!(
        post_task_event(
            "inspection-42",
            json!({"kind": "task_finished", "outcome": "abandoned"})
        )
        .0,
        200
    );
    assert_eq!(get_json(address, "/recording/status")["state"], "finished");
    assert_eq!(
        post_task_event("next-inspection", start_task),
        (200, json!({"recording_warning": null}))
    );
    assert_eq!(post_task_event("next-inspection", finished_task).0, 200);
    assert_eq!(get_json(address, "/recording/status")["state"], "finished");
    server.close();
    shutdown_requested.store(true, Ordering::Relaxed);
    loop_thread.join().unwrap();
}
