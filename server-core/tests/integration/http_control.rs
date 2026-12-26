#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "This integration-test target may abort on failed setup or unexpected outcomes."
)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::control_loop::ControlGroupSetup;
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_controller::plant::{Feedback, NoPhysicsStandIn, Plant, PlantWritePermit};
use hebbian_rua_core::server_api::DiscardTelemetry;
use hebbian_rua_core::server_api::HttpServer;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{LinkClient, RunningControlGroups};

const CONFIG: &str = include_str!("../support/two_joint_config.json");

fn request(address: SocketAddr, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let body = body.map_or_default(Value::to_string);
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn wait_for_state(address: SocketAddr, predicate: impl Fn(&Value) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, state) = request(address, "GET", "/state", None);
        if status == 200 && predicate(&state) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "server state did not arrive: {state}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn enable_control_group(address: SocketAddr, instance: &str, control_group: &str) {
    let (status, answer) = request(
        address,
        "POST",
        "/commands",
        Some(&json!({
            "operation_id": Uuid::new_v4(), "server_instance_id": instance,
            "control_group": control_group, "command": {"kind":"enable"}
        })),
    );
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["status"], "accepted", "{answer}");
}

fn start_job_server() -> (tempfile::TempDir, HttpServer) {
    let history_directory = tempfile::tempdir().unwrap();
    let server = HttpServer::start(
        "127.0.0.1:0",
        vec![],
        Arc::new(DiscardTelemetry),
        Arc::default(),
        |_, _| Ok(axum::Router::new()),
    )
    .unwrap();
    server
        .job_runtime()
        .attach_job_history(
            &history_directory.path().join("history.sqlite3"),
            hebbian_rua_core::runtime::HistorySources::none(),
        )
        .unwrap();
    (history_directory, server)
}

struct OverloadedPlant {
    inner: NoPhysicsStandIn,
    overloaded: Arc<AtomicBool>,
}

#[allow(
    clippy::disallowed_methods,
    reason = "This adapter supplies controllable feedback to the simulated plant."
)]
impl Plant for OverloadedPlant {
    fn read_feedback_into(&mut self, feedback: &mut Feedback) -> anyhow::Result<()> {
        self.inner.read_feedback_into(feedback)?;
        if self.overloaded.load(Ordering::Relaxed) {
            feedback.efforts[0] = 1000.0;
        }
        Ok(())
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
        self.inner.release(permit)
    }
}

#[test]
fn server_state_reports_and_clears_a_non_hardware_protective_trip() {
    let config = ControllerConfig::parse(CONFIG).unwrap();
    let authority = Arc::new(MotionAuthority::new());
    let (link, link_endpoint) = Link::new(&config, Arc::clone(&authority)).unwrap();
    let mut link_endpoint = Some(link_endpoint);
    let handle = link.handle();
    let mut client = LinkClient::connect(&handle);
    let server = HttpServer::start(
        "127.0.0.1:0",
        vec![],
        Arc::new(DiscardTelemetry),
        Arc::default(),
        |_, _| Ok(axum::Router::new()),
    )
    .unwrap();
    server
        .job_runtime()
        .attach_control_groups(BTreeMap::from([("arm".into(), handle)]), authority);
    let overloaded = Arc::new(AtomicBool::new(false));
    let _control_groups = RunningControlGroups::start(vec![(
        ControlGroupSetup::new(
            "arm".into(),
            config,
            OverloadedPlant {
                inner: NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
                overloaded: Arc::clone(&overloaded),
            },
            link_endpoint.take().unwrap(),
        ),
        link,
    )]);
    client.command(hebbian_contracts::Command::Enable);
    client.read_until(|event| {
        matches!(event, hebbian_contracts::Event::State(sample) if sample.mode == hebbian_contracts::ControlGroupMode::Holding)
    });

    let address = server.local_address();
    overloaded.store(true, Ordering::Relaxed);
    wait_for_state(address, |state| {
        let control_group = &state["control_groups"][0];
        control_group["fault"].is_null()
            && control_group["active_trip"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty())
    });
    overloaded.store(false, Ordering::Relaxed);
    wait_for_state(address, |state| {
        let control_group = &state["control_groups"][0];
        control_group["mode"] == "holding" && control_group["active_trip"].is_null()
    });
}

fn grouped_control_group_config(x: f64) -> ControllerConfig {
    let mut input = ControllerConfig::parse(CONFIG).unwrap().into_input();
    input.urdf = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/two_joint.urdf").into();
    input.tool_link = Some("lower".into());
    input.self_collision = Some(hebbian_contracts::SelfCollisionConfig {
        penetration_tolerance_meters: 0.001,
        allowed_collision_pairs: vec![["upper".into(), "lower".into()]],
    });
    input.base_pose = Some(hebbian_contracts::BasePose {
        position_meters: [x, 0.0, 0.0],
        yaw_radians: 0.0,
    });
    ControllerConfig::try_from(input).unwrap()
}

#[test]
fn compilation_and_lookup_recover_after_arm_assignment() {
    let (_history_directory, server) = start_job_server();
    let address = server.local_address();
    let job = json!({"steps": [{"control_groups": {"arm": {
        "kind": "move", "goal": {"kind": "joints", "joints": [0.1, -0.1]}
    }}}]});
    let compile = || request(address, "POST", "/jobs/compile", Some(&job));
    let lookup = |id: &str| request(address, "GET", &format!("/jobs/compiled/{id}"), None);
    assert_eq!((compile().0, lookup("unknown").0), (503, 503));

    let authority = Arc::new(MotionAuthority::new());
    let (link, _endpoint) =
        Link::new(&grouped_control_group_config(0.0), Arc::clone(&authority)).unwrap();
    server
        .job_runtime()
        .attach_control_groups(BTreeMap::from([("arm".into(), link.handle())]), authority);

    assert_eq!(lookup("unknown").0, 404);
    let (status, response) = compile();
    assert_eq!(status, 200, "{response}");
    let artifact = &response["artifact"];
    let id = artifact["compilation_id"].as_str().unwrap();
    assert_eq!(lookup(id), (200, artifact.clone()));
    server.close();
}

#[test]
fn cancelling_a_job_stops_both_reserved_control_groups() {
    let first_config = grouped_control_group_config(0.0);
    let second_config = grouped_control_group_config(1.0);
    let control = Arc::new(MotionAuthority::new());
    let (first, first_endpoint) = Link::new(&first_config, Arc::clone(&control)).unwrap();
    let (second, second_endpoint) = Link::new(&second_config, Arc::clone(&control)).unwrap();
    let (_history_directory, server) = start_job_server();
    server.job_runtime().attach_control_groups(
        BTreeMap::from([
            ("first".into(), first.handle()),
            ("second".into(), second.handle()),
        ]),
        control,
    );
    let _control_groups = RunningControlGroups::start(vec![
        (
            ControlGroupSetup::new(
                "first".into(),
                first_config,
                NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
                first_endpoint,
            ),
            first,
        ),
        (
            ControlGroupSetup::new(
                "second".into(),
                second_config,
                NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
                second_endpoint,
            ),
            second,
        ),
    ]);
    let address = server.local_address();
    wait_for_state(address, |state| {
        state["control_groups"]
            .as_array()
            .is_some_and(|control_groups| {
                control_groups.len() == 2
                    && control_groups
                        .iter()
                        .all(|control_group| !control_group["sampled_unix_nano"].is_null())
            })
    });
    let (_, identity) = request(address, "GET", "/instance", None);
    let instance = identity["id"].as_str().unwrap();
    for control_group in ["first", "second"] {
        enable_control_group(address, instance, control_group);
    }
    wait_for_state(address, |state| {
        state["control_groups"]
            .as_array()
            .is_some_and(|control_groups| {
                control_groups
                    .iter()
                    .all(|control_group| control_group["mode"] == "holding")
            })
    });
    let (status, _) = request(
        address,
        "POST",
        "/commands",
        Some(&json!({
            "operation_id": Uuid::new_v4(), "server_instance_id": instance,
            "control_group": "first", "command": {"kind":"move_to_joints", "joints":[1.5,-1.5]}
        })),
    );
    assert_eq!(status, 422);
    let run_id = Uuid::new_v4();
    let movement = json!({
        "kind": "move",
        "goal": {"kind":"joints", "joints":[1.5,-1.5]}, "max_joint_speed":0.2
    });
    let (status, response) = request(
        address,
        "POST",
        "/job-runs",
        Some(&json!({
            "request_id": run_id, "server_instance_id": instance,
            "purpose": "Cancel coordinated motion",
            "program": {"kind": "source", "job": {"steps":[{"control_groups":{"first":movement,"second":movement}}]}}
        })),
    );
    assert_eq!(status, 200, "{response}");
    wait_for_state(address, |state| {
        state["control_groups"]
            .as_array()
            .is_some_and(|control_groups| {
                control_groups
                    .iter()
                    .all(|control_group| control_group["mode"] == "moving")
            })
    });
    let (status, _) = request(address, "POST", &format!("/job-runs/{run_id}/cancel"), None);
    assert_eq!(status, 204);
    let (status, run) = request(
        address,
        "GET",
        &format!("/job-runs/{run_id}/completion"),
        None,
    );
    assert_eq!(status, 200, "{run}");
    assert_eq!(run["phase"]["state"], "canceled", "{run}");
    wait_for_state(address, |state| {
        state["control_groups"]
            .as_array()
            .is_some_and(|control_groups| {
                control_groups
                    .iter()
                    .all(|control_group| control_group["mode"] == "holding")
            })
    });
}

#[test]
fn a_job_stops_when_its_required_camera_becomes_unavailable() {
    let mut input = ControllerConfig::parse(CONFIG).unwrap().into_input();
    input.urdf = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/two_joint.urdf").into();
    input.tool_link = Some("lower".into());
    let config = ControllerConfig::try_from(input).unwrap();
    let authority = Arc::new(MotionAuthority::new());
    let (link, endpoint) = Link::new(&config, Arc::clone(&authority)).unwrap();
    let (_history_directory, server) = start_job_server();
    server
        .job_runtime()
        .attach_control_groups(BTreeMap::from([("arm".into(), link.handle())]), authority);
    let camera_available = Arc::new(AtomicBool::new(true));
    server.job_runtime().attach_camera_inventory(Arc::new({
        let camera_available = Arc::clone(&camera_available);
        move || {
            let available = camera_available.load(Ordering::Relaxed);
            Box::pin(async move {
                Some(vec![hebbian_contracts::CameraListing {
                    name: "overhead".into(),
                    available,
                }])
            })
        }
    }));
    let _control_groups = RunningControlGroups::start(vec![(
        ControlGroupSetup::new(
            "arm".into(),
            config,
            NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
            endpoint,
        ),
        link,
    )]);
    let address = server.local_address();
    wait_for_state(address, |state| {
        !state["control_groups"][0]["sampled_unix_nano"].is_null()
    });
    let (_, identity) = request(address, "GET", "/instance", None);
    let instance = identity["id"].as_str().unwrap();
    enable_control_group(address, instance, "arm");
    wait_for_state(address, |state| {
        state["control_groups"][0]["mode"] == "holding"
    });
    let run_id = Uuid::new_v4();
    let (status, response) = request(
        address,
        "POST",
        "/job-runs",
        Some(&json!({
            "request_id": run_id, "server_instance_id": instance,
            "purpose": "Monitor a required simulator camera during motion",
            "required_cameras": ["overhead"],
            "program": {"kind": "source", "job": { "steps": [{ "control_groups": { "arm": {
                "kind": "move",
                "goal": { "kind": "joints", "joints": [1.5, -1.5] },
                "max_joint_speed": 0.15
            } } }] }}
        })),
    );
    assert_eq!(status, 200, "{response}");
    wait_for_state(address, |state| {
        state["control_groups"][0]["mode"] == "moving"
    });
    camera_available.store(false, Ordering::Relaxed);
    let (status, run) = request(
        address,
        "GET",
        &format!("/job-runs/{run_id}/completion"),
        None,
    );
    assert_eq!(status, 200, "{run}");
    assert_eq!(run["phase"]["state"], "stopped", "{run}");
    assert_eq!(
        run["phase"]["failure"]["detail"],
        "Required camera overhead is unavailable"
    );
    wait_for_state(address, |state| {
        state["control_groups"][0]["mode"] == "holding"
    });
}
