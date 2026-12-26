#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "This integration-test target may abort on failed setup or unexpected outcomes."
)]

#[path = "../controller_process/management.rs"]
mod management;
#[path = "../controller_process/tls.rs"]
mod tls;

use super::controller_records;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use hebbian_contracts::{Command as ControlGroupCommand, ControlGroupMode, Event};
use hebbian_rua_controller::controller_transport::ControllerConnection;
use hebbian_rua_controller::controller_transport::{
    ControllerAnswer, ControllerEvent, ControllerMessage, ControllerRequest, ControllerRequestId,
};
use hebbian_rua_server::controller_process::{ControllerLaunch, ControllerProcess, PlantSelection};

fn remote_credential(controller: &str) -> anyhow::Result<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"))
        .args(["controller-credential", controller])
        .env(
            "RUA_CONTROLLER_ROOT_KEY",
            hex::encode((0u8..32).collect::<Vec<_>>()),
        )
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct ControllerChild(ControllerProcess);

impl Drop for ControllerChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let pid = nix::unistd::Pid::from_raw(i32::try_from(self.0.process_id()).unwrap());
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

fn write_simulated_config(root: &Path, directory: &Path) -> PathBuf {
    let executable = env!("CARGO_BIN_EXE_hebbian-rua-server");
    let config_output = Command::new(executable)
        .current_dir(root)
        .args([
            "config",
            "--profile",
            "so101-sim-only-no-real-arm",
            "--control-group",
            "arm",
            "--urdf-limits",
            "--profile-directory",
        ])
        .arg(root.join("robots"))
        .output()
        .unwrap();
    assert!(
        config_output.status.success(),
        "{}",
        String::from_utf8_lossy(&config_output.stderr)
    );
    let mut config: serde_json::Value = serde_json::from_slice(&config_output.stdout).unwrap();
    config["trace_directory"] = directory.join("traces").to_str().unwrap().into();
    let config_path = directory.join("arm.json");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    config_path
}

async fn connect_client(client: &hebbian_rua::RuaClient) -> anyhow::Result<()> {
    client
        .connect_to_robot(&hebbian_contracts::ConnectRequest {
            client: "test".to_owned().try_into().map_err(anyhow::Error::msg)?,
            record: false,
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn an_empty_server_serves_health_and_respects_inventory_access() -> anyhow::Result<()> {
    use reqwest::StatusCode;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    for managed in [false, true] {
        let directory = tempfile::tempdir()?;
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"));
        command
            .current_dir(directory.path())
            .env_clear()
            .env("HOME", directory.path())
            .env(
                "HEBBIAN_PROFILE_DIRECTORY",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../robots"),
            )
            .args([
                "serve",
                "--configuration-directory",
                "configurations",
                "--http-address",
                "127.0.0.1:0",
                "--local-only-no-remote-cameras",
            ])
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if managed {
            command
                .env("RUA_MANAGEMENT_TOKEN", uuid::Uuid::new_v4().to_string())
                .env("RUA_REQUIRE_CONTROLLER_MEMBERSHIP", "true");
        }
        let mut server = command.spawn()?;
        let mut output = BufReader::new(server.stderr.take().unwrap()).lines();
        let root = tls::wait_for_http_address(&mut output).await?;
        let health = client
            .get(format!("{root}/health"))
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(health.json::<Value>().await?, json!({"status":"ok"}));
        let robots = client.get(format!("{root}/v1/robots")).send().await?;
        assert_eq!(robots.error_for_status()?.json::<Value>().await?, json!([]));
        for removed in ["v1/controllers", "v1/arms"] {
            let response = client.get(format!("{root}/{removed}")).send().await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{removed}");
        }
        let unknown = client
            .get(format!("{root}/v1/controllers/main/state"))
            .send()
            .await?;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        server.kill().await?;
    }
    Ok(())
}

#[tokio::test]
async fn local_workspace_assignments_survive_server_restart() -> anyhow::Result<()> {
    use reqwest::StatusCode;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("configuration");
    controller_records::write(
        &config,
        &json!({"main": {"deployment": {"mode": "stand_in"},
            "control_groups": {"left": controller_records::simulated_control_group(None)}}}),
    )?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let database = directory.path().join("workspaces.sqlite3");
    let mut workspace = None;
    for _ in 0..2 {
        let runtime = tempfile::tempdir()?;
        let mut server = server_command(&checkout, runtime.path(), &config)
            .env("RUA_WORKSPACE_DATABASE", &database)
            .spawn()?;
        let mut output = BufReader::new(server.stderr.take().unwrap()).lines();
        let root = tls::wait_for_http_address(&mut output).await?;
        let workspaces_url = format!("{root}/v1/workspaces");
        let read = |url: String| {
            let client = &client;
            async move {
                client
                    .get(url)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await
            }
        };
        let workspaces = read(workspaces_url.clone()).await?;
        let home = workspace
            .clone()
            .unwrap_or_else(|| workspaces["workspaces"][0]["workspace"]["id"].clone());
        let home_id = home.as_str().unwrap_or_default();
        let assigned = read(format!("{workspaces_url}/{home_id}/control-groups")).await?;
        assert_eq!(assigned["control_groups"][0]["id"], "left");
        assert_eq!(assigned["control_groups"][0]["workspace_id"], home);
        let robots = read(format!("{root}/v1/robots")).await?;
        assert_eq!(robots[0]["workspace_id"], home);
        assert_eq!(assigned["control_groups"][0]["robot_id"], robots[0]["id"]);
        if let Some(expected) = &workspace {
            assert!(
                workspaces["workspaces"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|membership| {
                        membership["workspace"]["id"] == *expected
                            && membership["workspace"]["name"] == "Lab"
                    })
            );
        } else {
            assert_eq!(workspaces["workspaces"][0]["workspace"]["name"], "Default");
            let response = client
                .post(&workspaces_url)
                .header("Origin", "https://elsewhere.example")
                .json(&json!({"name": "Cross-origin"}))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            let created = client
                .post(&workspaces_url)
                .json(&json!({"name": " Lab "}))
                .send()
                .await?;
            assert_eq!(created.status(), StatusCode::CREATED);
            let created: Value = created.json().await?;
            let id = created["workspace_id"].as_str().unwrap();
            let destination = format!("{workspaces_url}/{id}/control-groups");
            let invalid = client
                .post(&destination)
                .json(&json!({"control_group_id": "missing"}))
                .send()
                .await?;
            assert_eq!(invalid.status(), StatusCode::NOT_FOUND);
            let assigned = client
                .post(&destination)
                .json(&json!({"control_group_id": "left"}))
                .send()
                .await?;
            assert_eq!(assigned.status(), StatusCode::OK);
            workspace = Some(created["workspace_id"].clone());
        }
        server.kill().await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_workspaces_use_verified_membership_and_hide_the_arm_runtime() -> anyhow::Result<()>
{
    use reqwest::StatusCode;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let directory = tempfile::tempdir()?;
    let issuer = workspace_test_identity().await?;
    let config = directory.path().join("configuration");
    let identity_config = directory.path().join("oidc.json");
    let control_group = |offset: f64| {
        json!({"source": "profile", "profile": "so101-sim-only-no-real-arm", "profile_control_group": "arm",
            "base_pose": {"position_meters": [0.0, offset, 0.0], "yaw_radians": 0.0}})
    };
    controller_records::write(
        &config,
        &json!({"main": {"deployment": {"mode": "stand_in"},
            "control_groups": {"left": control_group(0.2), "right": control_group(-0.2)}}}),
    )?;
    std::fs::write(
        &identity_config,
        serde_json::to_vec(&json!({
            "api_url": "https://rua.example",
            "issuer": issuer,
            "audience": "rua-api",
            "cli_client_id": "rua-native",
        "scopes": ["openid", "offline_access", "rua-api"],
            "introspection_url": format!("{issuer}/introspect"),
            "introspection_client_id": "rua-server",
            "client_ip_header": "x-rua-client-ip",
            "operator_subject": "operator"
        }))?,
    )?;
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut server = server_command(&checkout, directory.path(), &config)
        .env(
            "RUA_WORKSPACE_DATABASE",
            directory.path().join("workspaces.sqlite3"),
        )
        .env("RUA_WORKSPACE_OIDC_CONFIG", &identity_config)
        .env("RUA_WORKSPACE_INTROSPECTION_SECRET", "fixture-secret")
        .spawn()?;
    let mut output = BufReader::new(server.stderr.take().unwrap()).lines();
    let root = tls::wait_for_http_address(&mut output).await?;
    let client = reqwest::Client::builder()
        .default_headers(reqwest::header::HeaderMap::from_iter([(
            reqwest::header::HeaderName::from_static("x-rua-client-ip"),
            reqwest::header::HeaderValue::from_static("192.0.2.1"),
        )]))
        .timeout(Duration::from_secs(5))
        .build()?;
    verify_shared_rejects_invalid_tokens(&client, &format!("{root}/v1/workspaces")).await?;
    let profile: Value = client
        .get(format!("{root}/rua-cloud.json"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        profile,
        json!({"apiUrl": "https://rua.example", "oidcIssuer": issuer, "clientId": "rua-native", "scopes": ["openid", "offline_access", "rua-api"]})
    );
    for path in [
        "/state",
        "/v1/controllers/main/configuration/runtime/state",
        "/workspaces",
    ] {
        assert_eq!(
            client
                .get(format!("{root}{path}"))
                .bearer_auth("operator")
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    verify_shared_membership(&client, &root).await?;
    server.kill().await?;
    Ok(())
}

async fn verify_shared_rejects_invalid_tokens(
    client: &reqwest::Client,
    workspaces: &str,
) -> anyhow::Result<()> {
    use reqwest::StatusCode;

    for token in [
        "wrong-issuer",
        "wrong-client",
        "wrong-audience",
        "expired",
        "inactive",
        "refresh",
    ] {
        assert_eq!(
            client
                .get(workspaces)
                .bearer_auth(token)
                .send()
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        client.get(workspaces).send().await?.status(),
        StatusCode::UNAUTHORIZED
    );
    for invalid in ["junk token".to_owned(), "x".repeat(8193)] {
        assert_eq!(
            client
                .get(workspaces)
                .bearer_auth(invalid)
                .send()
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    Ok(())
}

async fn verify_shared_membership(client: &reqwest::Client, root: &str) -> anyhow::Result<()> {
    use reqwest::StatusCode;
    use serde_json::{Value, json};

    let workspaces = format!("{root}/v1/workspaces");
    let catalog: Value = client
        .get(&workspaces)
        .bearer_auth("operator")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let default = catalog["workspaces"][0]["workspace"]["id"]
        .as_str()
        .unwrap();
    let right_members = assign_right_control_group_to_new_workspace(client, &workspaces).await?;
    let members = format!("{workspaces}/{default}/members");
    let default_control_groups = format!("{workspaces}/{default}/control-groups");
    let get_control_groups = || {
        client
            .get(&default_control_groups)
            .bearer_auth("teammate")
            .send()
    };
    assert_eq!(get_control_groups().await?.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        client
            .post(&members)
            .bearer_auth("teammate")
            .json(&json!({"subject":"teammate","role":"admin"}))
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(&members)
            .bearer_auth("operator")
            .json(&json!({"subject":"teammate","role":"member"}))
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let catalog: Value = client
        .get(&workspaces)
        .bearer_auth("teammate")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(catalog["workspaces"][0]["role"], "member");
    assert_eq!(
        get_control_groups()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?["control_groups"][0]["id"],
        "left"
    );
    assert_eq!(
        client
            .post(format!("{workspaces}/{default}/control-groups"))
            .bearer_auth("teammate")
            .json(&json!({"control_group_id":"left"}))
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    verify_shared_discovery(client, root, &["left"], false).await?;
    set_test_membership(client, &right_members, "member").await?;
    verify_shared_discovery(client, root, &["left", "right"], false).await?;
    client
        .post(format!("{workspaces}/{default}/control-groups"))
        .bearer_auth("operator")
        .json(&json!({"control_group_id":"right"}))
        .send()
        .await?
        .error_for_status()?;
    verify_shared_discovery(client, root, &["left", "right"], true).await?;
    set_test_membership(client, &right_members, "remove").await?;
    set_test_membership(client, &members, "remove").await?;
    assert_eq!(get_control_groups().await?.status(), StatusCode::NOT_FOUND);
    verify_shared_discovery(client, root, &[], false).await?;
    Ok(())
}

async fn set_test_membership(
    client: &reqwest::Client,
    members: &str,
    role: &str,
) -> anyhow::Result<()> {
    client
        .post(members)
        .bearer_auth("operator")
        .json(&serde_json::json!({"subject":"teammate","role":role}))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

async fn assign_right_control_group_to_new_workspace(
    client: &reqwest::Client,
    workspaces: &str,
) -> anyhow::Result<String> {
    use serde_json::{Value, json};
    let created: Value = client
        .post(workspaces)
        .bearer_auth("operator")
        .json(&json!({"name": "Right control group lab"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let workspace = created["workspace_id"].as_str().unwrap();
    client
        .post(format!("{workspaces}/{workspace}/control-groups"))
        .bearer_auth("operator")
        .json(&json!({"control_group_id": "right"}))
        .send()
        .await?
        .error_for_status()?;
    Ok(format!("{workspaces}/{workspace}/members"))
}

// INVARIANT: The teammate sees the control groups of their workspaces, and the robot only
// once all of its control groups are in one workspace they belong to.
async fn verify_shared_discovery(
    client: &reqwest::Client,
    root: &str,
    visible_control_groups: &[&str],
    coordinated: bool,
) -> anyhow::Result<()> {
    use reqwest::StatusCode;
    use serde_json::Value;
    let teammate = |path: String| {
        client
            .get(format!("{root}{path}"))
            .header("x-rua-client-ip", "192.0.2.2")
            .bearer_auth("teammate")
            .send()
    };
    let memberships: Value = teammate("/v1/workspaces".into())
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut control_groups = Vec::new();
    for membership in memberships["workspaces"].as_array().into_iter().flatten() {
        let workspace = membership["workspace"]["id"].as_str().unwrap_or_default();
        let listed: Value = teammate(format!("/v1/workspaces/{workspace}/control-groups"))
            .await?
            .error_for_status()?
            .json()
            .await?;
        for control_group in listed["control_groups"].as_array().into_iter().flatten() {
            control_groups.push(control_group["id"].as_str().unwrap_or_default().to_owned());
        }
    }
    control_groups.sort();
    assert_eq!(control_groups, visible_control_groups);
    let robots: Vec<hebbian_contracts::Robot> = teammate("/v1/robots".into())
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(robots.len(), usize::from(coordinated), "{robots:?}");
    if let Some(robot) = robots.first() {
        let state = teammate(format!("/v1/robots/{}/state", robot.id)).await?;
        assert_eq!(state.status(), StatusCode::OK);
    }
    let unknown = teammate(format!("/v1/robots/{}/state", uuid::Uuid::new_v4())).await?;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    Ok(())
}

async fn workspace_test_identity() -> anyhow::Result<String> {
    use axum::{Form, Json, Router, http::HeaderMap, routing::post};
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let issuer = format!("http://{}", listener.local_addr()?);
    let expected_issuer = issuer.clone();
    let expiry = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 3600;
    let router = Router::new().route("/introspect", post(move |headers: HeaderMap, Form(fields): Form<HashMap<String, String>>| async move {
        assert_eq!(headers["authorization"], "Basic cnVhLXNlcnZlcjpmaXh0dXJlLXNlY3JldA==");
        assert_eq!(fields["token_type_hint"], "access_token");
        let token = fields["token"].as_str();
            assert!(token.len() < 128 && !token.contains(' '));
        Json(json!({
            "active": matches!(token, "operator" | "teammate" | "wrong-issuer" | "wrong-client" | "wrong-audience" | "expired" | "refresh"),
            "iss": if token == "wrong-issuer" { "https://other.example" } else { &expected_issuer },
            "aud": [if token == "wrong-audience" { "unrelated" } else { "rua-api" }],
            "sub": if token == "operator" { "operator" } else { "teammate" },
            "exp": if token == "expired" { 1 } else { expiry },
            "token_type": if token == "refresh" { "Refresh" } else { "Bearer" },
            "client_id": if token == "wrong-client" { "unrelated-client" } else { "rua-native" }
        }))
    }));
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok(issuer)
}

#[test]
fn check_setup_projects_the_assignment_without_launch_files_or_credentials() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("configuration");
    let control_group = |offset: f64| {
        serde_json::json!({
            "source":"profile", "profile":"so101-sim-only-no-real-arm", "profile_control_group":"arm",
            "base_pose":{"position_meters":[0.0,offset,0.0], "yaw_radians":0.0}
        })
    };
    controller_records::write(
        &source,
        &serde_json::json!({"pair":{
            "control_groups":{"left":control_group(0.2),"right":control_group(-0.2)},
            "deployment":{"mode":"stand_in"},
            "media_address":"127.0.0.1:8871","usb_cameras":{"wrist":"/dev/not-attached"}
        }}),
    )?;
    let check = Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"))
        .current_dir(directory.path())
        .env_remove("RUA_CHECK_SETUP_UNSET_CREDENTIAL")
        .args(["check-setup", "--profile-directory"])
        .arg(root.join("robots"))
        .arg("--configuration-directory")
        .arg(&source)
        .args([
            "--work-directory",
            "work",
            "--trace-directory",
            "trace",
            "--recordings-directory",
            "recordings",
        ])
        .output()?;
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&check.stdout)?;
    let group: hebbian_contracts::GroupConfiguration =
        serde_json::from_value(report["groups"]["pair"].clone())?;
    assert_eq!(group.control_groups.len(), 2);
    assert!(group.cameras.contains_key("wrist"));
    assert_eq!(directory.path().read_dir()?.count(), 1);
    Ok(())
}

#[test]
#[allow(clippy::too_many_lines)]
fn simulated_controller_runs_in_a_child_and_exits_when_server_disconnects() {
    let executable = env!("CARGO_BIN_EXE_hebbian-rua-server");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temporary = tempfile::tempdir().unwrap();
    let config_path = write_simulated_config(root, temporary.path());
    let child = ControllerProcess::start(&ControllerLaunch {
        executable: executable.into(),
        control_groups: vec![("arm".into(), config_path)],
        plant: PlantSelection::NoPhysicsStandIn { lag_seconds: 0.05 },
    })
    .unwrap();
    let mut child = ControllerChild(child);
    let deadline = Instant::now() + Duration::from_secs(15);
    let socket = loop {
        match child.0.try_accept() {
            Ok(Some(socket)) => break socket,
            Ok(None) => {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "controller exited before connecting"
                );
                assert!(Instant::now() < deadline, "controller did not connect");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accept controller: {error:#}"),
        }
    };
    let mut server = socket;
    let instance = child.0.instance();
    let timed_connection = server.duplicate().unwrap();
    let (finished, watch_test) = std::sync::mpsc::channel::<()>();
    let watchdog = thread::spawn(move || {
        if watch_test.recv_timeout(Duration::from_secs(5)).is_err() {
            let _ = timed_connection.close();
        }
    });
    assert!(matches!(
        server.receive_message(instance).unwrap(),
        ControllerMessage::Ready(None)
    ));
    loop {
        if matches!(server.receive_message(instance).unwrap(), ControllerMessage::Event(ControllerEvent { event, .. }) if matches!(*event, Event::State(ref sample) if sample.mode == ControlGroupMode::Disabled))
        {
            break;
        }
        assert!(Instant::now() < deadline, "no disabled feedback");
    }
    server
        .send_message(
            instance,
            &ControllerMessage::Request {
                request_id: ControllerRequestId(0),
                control_group: "arm".into(),
                request: ControllerRequest::Submit {
                    command: Box::new(ControlGroupCommand::Enable),
                    fencing_token: 0,
                    trace_context: None,
                },
            },
        )
        .unwrap();
    let mut accepted = false;
    let mut enabled = false;
    while !accepted || !enabled {
        match server.receive_message(instance).unwrap() {
            ControllerMessage::Answer {
                request_id: ControllerRequestId(0),
                answer: ControllerAnswer::Submitted(_),
            } => accepted = true,
            ControllerMessage::Event(ControllerEvent { event, .. }) if matches!(*event, Event::State(ref sample) if sample.mode == ControlGroupMode::Holding) =>
            {
                enabled = true;
            }
            ControllerMessage::Ready(_)
            | ControllerMessage::Activated(_)
            | ControllerMessage::Shutdown
            | ControllerMessage::Request { .. }
            | ControllerMessage::Answer { .. }
            | ControllerMessage::Event(_) => {}
        }
        assert!(Instant::now() < deadline, "controller did not enable");
    }
    server.close().unwrap();
    let _ = finished.send(());
    watchdog.join().unwrap();
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "controller survived its server connection"
        );
        thread::sleep(Duration::from_millis(10));
    }
    while !child.0.report_pipe_closed() {
        assert!(
            Instant::now() < deadline,
            "controller report pipe stayed open"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn controller_exits_when_server_dies_during_the_simulator_handshake()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let executable = env!("CARGO_BIN_EXE_hebbian-rua-server");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temporary = tempfile::tempdir()?;
    let config_path = write_simulated_config(root, temporary.path());
    let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    config["sim_plant"] = serde_json::json!({
        "connect_timeout_seconds": 60,
        "reply_timeout_seconds": 60,
    });
    std::fs::write(&config_path, serde_json::to_vec(&config)?)?;
    let mut server = tokio::process::Command::new("sh")
        .args([
            "-c",
            r#""$1" controller --server-pid "$$" --server-endpoint "$2" --instance "$3" --control-group "$4" --socket-directory "$5" & echo $!; wait"#,
            "server-supervisor",
        ])
        .arg(executable)
        .arg("http://127.0.0.1:1")
        .env("RUA_CONTROLLER_CREDENTIAL", "test-launch-credential")
        .arg(uuid::Uuid::new_v4().to_string())
        .arg(format!("arm={}", config_path.display()))
        .arg(temporary.path())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut output = BufReader::new(server.stdout.take().ok_or("no stdout")?);
    let mut line = String::new();
    let deadline = Duration::from_secs(5);
    tokio::time::timeout(deadline, output.read_line(&mut line)).await??;
    let controller_pid = line.trim().parse::<i32>()?;
    let result = tokio::time::timeout(deadline, async {
        let plant_socket = temporary.path().join("arm.plant.sock");
        let mut simulator = loop {
            if let Ok(socket) = tokio::net::UnixStream::connect(&plant_socket).await {
                break socket;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        simulator.write_all(b"{\"protocol_version\":").await?;
        // WHY: Sending more than the socket buffer establishes that the controller
        // has begun reading the hello, which remains incomplete.
        simulator.write_all(&vec![b' '; 512 * 1024]).await?;
        server.kill().await?;
        // WHY: The controller owns the inherited stdout pipe. EOF
        // observes exit independently of how soon the container reaps the orphan.
        let mut remainder = Vec::new();
        output.read_to_end(&mut remainder).await?;
        drop(simulator);
        Ok::<(), std::io::Error>(())
    })
    .await;
    if !matches!(result, Ok(Ok(()))) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(controller_pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    result??;
    Ok(())
}

#[test]
fn hardware_controller_refuses_unknown_backends_and_malformed_settings_before_connecting() {
    let executable = env!("CARGO_BIN_EXE_hebbian-rua-server");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temporary = tempfile::tempdir().unwrap();
    let config_path = write_simulated_config(root, temporary.path());
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["guard"] = serde_json::json!({
        "heartbeat_timeout_seconds": 0.5,
        "poll_seconds": 0.02,
        "hold_limit_seconds": 2.0
    });
    config["enable_checks"] = serde_json::json!({
        "preflight_drift_limit_radians": 0.01,
        "enable_drift_limit_radians": 0.01
    });
    for (name, diagnostic) in [
        (
            "unregistered",
            "Unknown controller backend \"unregistered\"",
        ),
        ("feetech", "Invalid Feetech settings"),
    ] {
        config["backend"] = serde_json::json!({"name": name, "settings": {}});
        std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let output = Command::new(executable)
            .current_dir(root)
            .env("RUA_CONTROLLER_CREDENTIAL", "unused")
            .args([
                "controller",
                "--server-endpoint",
                "http://127.0.0.1:1",
                "--hardware",
                "--control-group",
            ])
            .arg(format!("arm={}", config_path.display()))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains("Control group arm"), "{stderr}");
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
}

#[test]
fn incompatible_simulator_control_groups_fail_before_opening_plant_sockets() {
    let executable = env!("CARGO_BIN_EXE_hebbian-rua-server");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temporary = tempfile::tempdir().unwrap();
    let left_path = write_simulated_config(root, temporary.path());
    let right_path = temporary.path().join("right.json");
    let mut left: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&left_path).unwrap()).unwrap();
    left["sim_plant"] = serde_json::json!({
        "connect_timeout_seconds": 0.1,
        "reply_timeout_seconds": 0.1,
        "real_time": true
    });
    std::fs::write(&left_path, serde_json::to_vec(&left).unwrap()).unwrap();

    for (field, value, diagnostic) in [
        (
            "frequency",
            serde_json::json!(100.0),
            "share a control frequency",
        ),
        ("pacing", serde_json::json!(false), "share a pacing mode"),
    ] {
        let mut right = left.clone();
        if field == "frequency" {
            right["frequency_hertz"] = value;
        } else {
            right["sim_plant"]["real_time"] = value;
        }
        std::fs::write(&right_path, serde_json::to_vec(&right).unwrap()).unwrap();
        let output = Command::new(executable)
            .current_dir(root)
            .env("RUA_CONTROLLER_CREDENTIAL", "unused")
            .args([
                "controller",
                "--server-endpoint",
                "http://127.0.0.1:1",
                "--control-group",
            ])
            .arg(format!("left={}", left_path.display()))
            .arg("--control-group")
            .arg(format!("right={}", right_path.display()))
            .arg("--socket-directory")
            .arg(temporary.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(
            stderr.contains("left") && stderr.contains("right"),
            "{stderr}"
        );
        assert!(!temporary.path().join("left.plant.sock").exists());
        assert!(!temporary.path().join("right.plant.sock").exists());
    }
}

#[tokio::test]
async fn losing_one_robots_controller_leaves_the_other_robot_in_control()
-> Result<(), Box<dyn std::error::Error>> {
    use hebbian_rua::{RuaApi, RuaClient};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temporary = tempfile::tempdir()?;
    let work_directory = temporary.path().join("work");
    let mut server = launch_grouped_server(root, temporary.path())?;
    let mut output = BufReader::new(server.stderr.take().ok_or("no stderr")?).lines();
    let exercise = async {
        let address = loop {
            let line = output
                .next_line()
                .await?
                .ok_or("server exited before binding")?;
            if let Some(address) = line.strip_prefix("HTTP on ") {
                break address.to_owned();
            }
        };
        let _drain_output = tokio::spawn(async move {
            while output.next_line().await.is_ok_and(|line| line.is_some()) {}
        });
        let simulator = run_grouped_test_simulator(&work_directory).await?;
        let api = RuaApi::open(&address, None)?;
        let robot_serving = |control_group: &'static str| {
            let api = &api;
            async move {
                loop {
                    let robots = api.list_robots().await?;
                    assert_eq!(robots.len(), 2, "each controller is one robot: {robots:?}");
                    if let Some(robot) = robots.into_iter().find(|robot| {
                        robot
                            .control_groups
                            .iter()
                            .any(|entry| entry.name == control_group && entry.feedback_fresh)
                    }) {
                        return Ok::<_, Box<dyn std::error::Error>>(robot);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        let stand_in = robot_serving("left").await?;
        let simulation = robot_serving("right").await?;
        assert_ne!(stand_in.id, simulation.id);
        let stand_in = RuaClient::open_robot(&api, &stand_in.id, None)?;
        let simulation = RuaClient::open_robot(&api, &simulation.id, None)?;
        stand_in.wait_until_connected().await?;
        simulation.wait_until_connected().await?;

        let http = reqwest::Client::new();
        verify_robot_boundaries(&http, &address, &stand_in).await?;
        connect_client(&stand_in).await?;
        connect_client(&simulation).await?;
        stand_in.enable("left").await?;
        simulation.enable("right").await?;
        let (left_run, right_run) = tokio::try_join!(
            run_gripper_job(&stand_in, "left"),
            run_gripper_job(&simulation, "right")
        )?;
        assert_eq!(left_run.phase, hebbian_contracts::JobRunPhase::Completed);
        assert_eq!(right_run.phase, hebbian_contracts::JobRunPhase::Completed);
        stand_in.disable("left").await?;

        let pose = verify_current_pose_projects(&simulation, "right").await?;
        simulation.disable("right").await?;
        simulator.abort();
        let _ = simulator.await;
        verify_preview_refuses_disconnected_control_group(&simulation, "right", pose).await?;
        stand_in.enable("left").await?;
        assert!(simulation.enable("right").await.is_err());
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(30), exercise).await;
    if let Some(pid) = server.id() {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(pid)?),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
    let status = tokio::time::timeout(Duration::from_secs(8), server.wait()).await??;
    result??;
    assert!(status.success(), "server exited with {status}");
    Ok(())
}

async fn verify_current_pose_projects(
    robot: &hebbian_rua::RuaClient,
    control_group: &str,
) -> Result<hebbian_contracts::PreviewPose, Box<dyn std::error::Error>> {
    let state = robot.get_state().await?;
    let current = state
        .control_groups
        .iter()
        .find(|entry| entry.control_group == control_group)
        .ok_or("missing control group")?;
    let pose = hebbian_contracts::PreviewPose {
        position: current.tool.as_ref().ok_or("missing tool pose")?.position,
        orientation: None,
        max_joint_speed: None,
        max_joint_acceleration: None,
        max_joint_jerk: None,
    };
    let preview = robot
        .preview_pose_candidates(control_group, vec![(None, pose.clone())])
        .await?;
    assert!(matches!(
        preview[0].answer,
        hebbian_contracts::PreviewAnswer::Projected { .. }
    ));
    Ok(pose)
}

async fn verify_robot_boundaries(
    http: &reqwest::Client,
    address: &str,
    stand_in: &hebbian_rua::RuaClient,
) -> Result<(), Box<dyn std::error::Error>> {
    use hebbian_contracts::{ControlGroupCommand, Job, JobStep};

    let other_robots_control_group = Job {
        steps: vec![JobStep::single(
            "right",
            ControlGroupCommand::Gripper {
                gripper_opening: 0.5,
                max_joint_speed: None,
            },
        )],
    };
    assert!(
        stand_in
            .start_job(
                other_robots_control_group,
                "Move another robot's control group".into()
            )
            .await
            .is_err(),
        "a robot accepted a job for a control group it does not have"
    );
    let missing = http
        .get(format!(
            "{address}/v1/robots/{}/state",
            uuid::Uuid::new_v4()
        ))
        .send()
        .await?;
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    for removed in ["/controllers", "/state", "/v1/arms"] {
        let response = http.get(format!("{address}{removed}")).send().await?;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND,
            "{removed}"
        );
    }
    Ok(())
}

async fn verify_preview_refuses_disconnected_control_group(
    client: &hebbian_rua::RuaClient,
    control_group: &str,
    pose: hebbian_contracts::PreviewPose,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let state = client.get_state().await?;
        if state
            .control_groups
            .iter()
            .any(|entry| entry.control_group == control_group && entry.sampled_unix_nano.is_none())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let preview = client
        .preview_pose_candidates(control_group, vec![(None, pose)])
        .await?;
    assert!(
        matches!(&preview[0].answer, hebbian_contracts::PreviewAnswer::Refused {
            reason: hebbian_contracts::RejectionReason::ControlGroupBusy,
            detail,
        } if detail == "No fresh feedback from the control group"),
        "offline control group preview returned {preview:?}"
    );
    Ok(())
}

fn free_loopback_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

fn launch_grouped_server(
    root: &Path,
    directory: &Path,
) -> Result<tokio::process::Child, Box<dyn std::error::Error>> {
    let configuration = directory.join("configuration");
    std::fs::write(
        directory.join("right.toml"),
        "extends = \"so101-sim-only-no-real-arm\"\n[control]\nfrequency_hertz = 25\n",
    )?;
    std::fs::write(
        directory.join("server.json"),
        serde_json::to_vec(&serde_json::json!({}))?,
    )?;
    controller_records::write(
        &configuration,
        &serde_json::json!({
            "stand_in": {"deployment": {"mode": "stand_in"},
                "control_groups": {"left": controller_records::simulated_control_group(None)},
                "media_address": format!("127.0.0.1:{}", free_loopback_port()?)},
            "simulation": {"deployment": {"mode": "simulator"},
                "control_groups": {"right": {"source": "profile", "profile": "right.toml", "profile_control_group": "arm"}},
                "media_address": format!("127.0.0.1:{}", free_loopback_port()?)}
        }),
    )?;
    Ok(server_command(root, directory, &configuration)
        .arg("--config")
        .arg(directory.join("server.json"))
        .spawn()?)
}

pub(super) fn server_command(
    root: &Path,
    directory: &Path,
    configuration_directory: &Path,
) -> tokio::process::Command {
    let mut server = server_command_with_media(root, directory, configuration_directory);
    server.arg("--local-only-no-remote-cameras");
    server
}

pub(super) fn server_command_with_media(
    root: &Path,
    directory: &Path,
    configuration_directory: &Path,
) -> tokio::process::Command {
    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"));
    server
        .current_dir(root)
        .args(["serve", "--profile-directory"])
        .arg(root.join("robots"))
        .arg("--configuration-directory")
        .arg(configuration_directory)
        .arg("--work-directory")
        .arg(directory.join("work"))
        .arg("--trace-directory")
        .arg(directory.join("traces"))
        .arg("--recordings-directory")
        .arg(directory.join("recordings"))
        // WHY: Servers on one machine share the workspace catalog by default, and
        // parallel tests reuse controller names.
        .env(
            "RUA_WORKSPACE_DATABASE",
            directory.join("workspaces.sqlite3"),
        )
        .args([
            "--http-address",
            "127.0.0.1:0",
            "--media-address",
            "127.0.0.1:0",
            "--simulator-reply-seconds",
            "1",
        ])
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    server
}

async fn run_grouped_test_simulator(
    work_directory: &Path,
) -> Result<tokio::task::JoinHandle<()>, Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let plant_socket = work_directory.join("right.plant.sock");
    let simulator = loop {
        if let Ok(socket) = tokio::net::UnixStream::connect(&plant_socket).await {
            break socket;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let control_group: serde_json::Value =
        serde_json::from_slice(&std::fs::read(work_directory.join("right.json"))?)?;
    let joint_count = usize::try_from(
        control_group["joint_count"]
            .as_u64()
            .ok_or("missing joint count")?,
    )?;
    let mut state = serde_json::json!({
        "positions": vec![0.0; joint_count], "velocities": vec![0.0; joint_count],
        "efforts": vec![0.0; joint_count], "gripper_angle": 0.0,
    });
    let hello = serde_json::json!({
        "protocol_version": 1, "joint_names": control_group["driven_joints"], "state": state,
    });
    let mut simulator = BufReader::new(simulator);
    simulator.write_all(format!("{hello}\n").as_bytes()).await?;
    Ok(tokio::spawn(async move {
        let mut command = String::new();
        while simulator
            .read_line(&mut command)
            .await
            .is_ok_and(|length| length > 0)
        {
            let step: serde_json::Value =
                serde_json::from_str(&command).expect("valid simulator step");
            if let Some(angle) = step["gripper_angle"].as_f64() {
                state["gripper_angle"] = angle.into();
            }
            if simulator
                .write_all(format!("{state}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
            command.clear();
        }
    }))
}

async fn verify_observation_only_job_refusal(
    client: &hebbian_rua::RuaClient,
) -> Result<(), Box<dyn std::error::Error>> {
    use hebbian_contracts::{ControlGroupCommand, Job, JobStep, MoveGoal};
    let description = client.describe_robot().await?;
    let capabilities = &description.control_groups["arm"];
    assert!(!capabilities.supports_joint_moves);
    assert!(!capabilities.supports_pose_moves);
    assert_eq!(
        capabilities.gripper_access,
        Some(hebbian_contracts::PlantAccess::ObservationOnly)
    );

    for command in [
        ControlGroupCommand::Move {
            goal: MoveGoal::Joints {
                joints: vec![0.2, -0.4, 0.5, 0.0, 0.0],
            },
            at_seconds: None,
            gripper_opening: None,
            max_joint_speed: None,
            max_joint_acceleration: None,
            max_joint_jerk: None,
            waypoints: Vec::new(),
        },
        ControlGroupCommand::Gripper {
            gripper_opening: 0.5,
            max_joint_speed: None,
        },
        ControlGroupCommand::Rehome,
    ] {
        let refusal = client
            .run_job(
                Job {
                    steps: vec![JobStep::single("arm", command)],
                },
                "Verify observation-only operation".into(),
            )
            .await
            .unwrap_err();
        assert!(
            refusal.to_string().contains("observation-only"),
            "{refusal}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_observation_only_backend_publishes_feedback_and_refuses_enable()
-> Result<(), Box<dyn std::error::Error>> {
    exercise_profile_example(
        "observation_only",
        hebbian_contracts::RobotReadiness::Ready,
        async |client, initial| {
            assert_eq!(initial.measured_joints, [0.1, -0.4, 0.5, 0.0, 0.0]);
            let refusal = client.enable("arm").await.unwrap_err();
            assert!(
                refusal.to_string().contains("observation-only"),
                "{refusal}"
            );
            verify_observation_only_job_refusal(client).await?;
            let state = client.get_state().await?;
            let control_group = &state.control_groups[0];
            assert_eq!(control_group.mode, ControlGroupMode::Disabled);
            assert_eq!(control_group.measured_joints, initial.measured_joints);
            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn a_rotary_joint_moves_and_returns_home_without_a_tool()
-> Result<(), Box<dyn std::error::Error>> {
    exercise_profile_example(
        "rotary_joint",
        hebbian_contracts::RobotReadiness::Disabled,
        verify_rotary_joint,
    )
    .await
}

async fn verify_joint_only_preview_and_interactive_refusals(
    client: &hebbian_rua::RuaClient,
    revision: u64,
    position: [f64; 3],
) -> Result<(), Box<dyn std::error::Error>> {
    use hebbian_contracts::{PreviewAnswer, PreviewPose};

    let interactive = client
        .start_interactive_job("turntable", revision, None)
        .await;
    assert!(
        matches!(interactive, Err(error) if error.to_string().contains("does not support pose"))
    );
    let pose = PreviewPose {
        position,
        orientation: None,
        max_joint_speed: None,
        max_joint_acceleration: None,
        max_joint_jerk: None,
    };
    let preview = client
        .preview_pose_candidates("turntable", vec![(None, pose)])
        .await?;
    assert!(
        matches!(&preview[0].answer, PreviewAnswer::Refused { detail, .. } if detail.contains("no tool"))
    );
    Ok(())
}

async fn verify_rotary_joint(
    client: &hebbian_rua::RuaClient,
    initial: hebbian_contracts::ControlGroupState,
) -> Result<(), Box<dyn std::error::Error>> {
    use hebbian_contracts::{
        CompilationOutcome, ControlGroupCommand, ControllerKind, Job, JobRunPhase, JobStep,
        MotionStrategy, MoveGoal, PoseOrientation,
    };

    let description = client.describe_robot().await?;
    let capabilities = &description.control_groups["turntable"];
    assert_eq!(capabilities.profile.as_deref(), Some("rotary-joint"));
    assert_eq!(initial.profile, capabilities.profile);
    assert_eq!(initial.description, capabilities.description);
    assert_eq!(capabilities.joint_names, ["rotation"]);
    assert_eq!(
        capabilities.effort_unit,
        Some(hebbian_contracts::EffortUnit::NewtonMetres)
    );
    assert_eq!(initial.effort_unit, capabilities.effort_unit);
    assert!(capabilities.supports_joint_moves);
    assert!(!capabilities.supports_pose_moves);
    assert_eq!(capabilities.gripper_access, None);
    assert_eq!(initial.controller, ControllerKind::Joints);
    assert_eq!(initial.measured_joints, [0.0]);
    assert_eq!(initial.tool, None);
    assert_eq!(initial.gripper_opening, None);
    assert_eq!(initial.jaw_closing_axis, None);

    client.enable("turntable").await?;
    let state = client
        .wait_for_state(|state| state.control_groups[0].mode == ControlGroupMode::Holding)
        .await?;
    let position = [0.0, 0.0, 0.05];
    verify_joint_only_preview_and_interactive_refusals(
        client,
        state.control_groups[0].revision,
        position,
    )
    .await?;

    let movement = |goal| Job {
        steps: vec![JobStep::single(
            "turntable",
            ControlGroupCommand::Move {
                goal,
                waypoints: Vec::new(),
                at_seconds: None,
                max_joint_speed: None,
                max_joint_acceleration: None,
                max_joint_jerk: None,
                gripper_opening: None,
            },
        )],
    };
    let pose = movement(MoveGoal::Pose {
        position,
        orientation: PoseOrientation::Quaternion {
            quaternion: [0.0, 0.0, 0.0, 1.0],
        },
    });
    let refusal = client
        .run_job(pose, "Refuse a pose without a tool".into())
        .await
        .unwrap_err();
    assert!(
        refusal.to_string().contains("does not support pose"),
        "{refusal}"
    );
    let rotation = movement(MoveGoal::Joints { joints: vec![0.4] });
    let CompilationOutcome::Compiled { artifact } = client.compile_job(&rotation).await? else {
        panic!("A joint move must compile without a tool");
    };
    let target = &artifact.targets["turntable"];
    assert_eq!(target.control_mode, MotionStrategy::PlannedJoints);
    assert_eq!(target.jaw_closing_axis, None);
    let result = client
        .run_compiled_job(
            &artifact.compilation_id,
            std::collections::BTreeMap::new(),
            Vec::new(),
            "Turn the platform".into(),
        )
        .await?;
    assert_eq!(result.phase, JobRunPhase::Completed);
    let reached = result.steps[0][0].record.achieved().unwrap();
    assert!((reached.joints[0] - 0.4).abs() < 0.01);
    assert_eq!(reached.position, None);
    assert_eq!(reached.quaternion, None);
    assert_eq!(reached.orientation, None);

    client.disable("turntable").await?;
    let home = client
        .wait_for_state(|state| state.control_groups[0].mode == ControlGroupMode::Disabled)
        .await?;
    assert!(home.control_groups[0].measured_joints[0].abs() < 0.01);
    Ok(())
}

async fn exercise_profile_example(
    name: &str,
    expected_readiness: hebbian_contracts::RobotReadiness,
    verify: impl AsyncFnOnce(
        &hebbian_rua::RuaClient,
        hebbian_contracts::ControlGroupState,
    ) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    use hebbian_rua::RuaClient;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temporary = tempfile::tempdir()?;
    let example = root.join("examples").join(name);
    let mut server = server_command(root, temporary.path(), &example.join("configuration"))
        .arg("--config")
        .arg(example.join("server.json"))
        .spawn()?;
    let mut output = BufReader::new(server.stderr.take().ok_or("no stderr")?).lines();
    let exercise = async {
        let address = loop {
            let line = output
                .next_line()
                .await?
                .ok_or("server exited before binding")?;
            if let Some(address) = line.strip_prefix("HTTP on ") {
                break address.to_owned();
            }
        };
        let _output = tokio::spawn(async move {
            while output.next_line().await.is_ok_and(|line| line.is_some()) {}
        });
        // WHY: The HTTP listener binds before the first event snapshot is available.
        let client = loop {
            match RuaClient::connect(&address).await {
                Ok(client) => break client,
                Err(hebbian_rua::Error::Connection(_)) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(error) => return Err(error.into()),
            }
        };
        let initial = loop {
            let state = client.get_state().await?;
            if let Some(control_group) = state
                .control_groups
                .into_iter()
                .find(|control_group| control_group.sampled_unix_nano.is_some())
            {
                break control_group;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(initial.mode, ControlGroupMode::Disabled);
        let inventory = hebbian_rua::RuaApi::open(&address, None)?
            .list_robots()
            .await?;
        let [installed_robot] = inventory.as_slice() else {
            return Err("expected one robot".into());
        };
        assert_eq!(installed_robot.readiness, expected_readiness);
        connect_client(&client).await?;
        verify(&client, initial).await
    };
    let result = tokio::time::timeout(Duration::from_secs(20), exercise).await;
    if let Some(pid) = server.id() {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(pid)?),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
    let status = tokio::time::timeout(Duration::from_secs(8), server.wait()).await??;
    result??;
    assert!(status.success(), "server exited with {status}");
    Ok(())
}

#[tokio::test]
async fn robots_keep_independent_reservations_and_stable_ids() -> anyhow::Result<()> {
    use hebbian_contracts::{
        ControlGroupMode, JobRunPhase, RobotReadiness, RobotReservation, SetRobotAliasRequest,
    };
    use hebbian_rua::{ConnectOptions, RuaApi, RuaClient};
    let directory = tempfile::tempdir()?;
    let (mut server, origin) = start_robot_lab(&directory).await?;
    let api = RuaApi::open(&origin, None)?;
    let discover = || api.list_robots();
    let robots = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let robots = discover().await?;
            if robots.len() == 2
                && robots
                    .iter()
                    .all(|robot| robot.readiness == RobotReadiness::Disabled)
            {
                return Ok::<_, anyhow::Error>(robots);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let pair = robots
        .iter()
        .find(|robot| robot.control_groups.len() == 2)
        .unwrap();
    let single = robots
        .iter()
        .find(|robot| robot.control_groups.len() == 1)
        .unwrap();
    assert_ne!(pair.id, single.id);
    assert!(pair.control_groups.iter().all(|control_group| {
        control_group
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| {
                capabilities.gripper_access == Some(hebbian_contracts::PlantAccess::Commandable)
            })
    }));
    api.set_robot_alias(
        &pair.id,
        &SetRobotAliasRequest {
            alias: "bench".into(),
        },
    )
    .await?;
    let pair_client =
        RuaClient::connect_through(&api, ConnectOptions::robot(&origin, "bench")).await?;
    let solo_client = RuaClient::open_robot(&api, &single.id, None)?;
    connect_client(&pair_client).await?;
    connect_client(&solo_client).await?;
    pair_client.enable("left").await?;
    pair_client.enable("right").await?;
    solo_client.enable("single").await?;
    let ready = discover().await?;
    assert_eq!(ready[0].alias.as_deref(), Some("bench"));
    assert_eq!(ready[0].id, pair.id);
    assert_eq!(
        api.get_robot(&pair.id).await?.alias.as_deref(),
        Some("bench")
    );
    assert!(
        ready
            .iter()
            .all(|robot| robot.readiness == RobotReadiness::Ready
                && robot.reservation == RobotReservation::Available
                && robot
                    .control_groups
                    .iter()
                    .all(|control_group| control_group.feedback_fresh)),
        "{ready:?}"
    );
    let (left_run, solo_run) = tokio::try_join!(
        run_gripper_job(&pair_client, "left"),
        run_gripper_job(&solo_client, "single")
    )?;
    assert_eq!(left_run.phase, JobRunPhase::Completed);
    assert_eq!(solo_run.phase, JobRunPhase::Completed);
    assert_eq!(left_run.steps[0][0].control_group, "left");
    assert_eq!(solo_run.steps[0][0].control_group, "single");
    pair_client.disable("left").await?;
    assert_eq!(
        solo_client.get_state().await?.control_groups[0].mode,
        ControlGroupMode::Holding
    );
    server.kill().await?;
    Ok(())
}

async fn start_robot_lab(
    directory: &tempfile::TempDir,
) -> anyhow::Result<(tokio::process::Child, String)> {
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let configuration = directory.path().join("configuration");
    let simulated = |offset: f64| {
        json!({"source": "profile", "profile": "so101-sim-only-no-real-arm", "profile_control_group": "arm",
        "base_pose": {"position_meters":[0.0,offset,0.0], "yaw_radians":0.0}})
    };
    controller_records::write(
        &configuration,
        &json!({
            "pair":{"control_groups":{"left":simulated(0.2),"right":simulated(-0.2)},"deployment":{"mode":"stand_in"},
                "media_address":format!("127.0.0.1:{}", free_loopback_port()?)},
            "solo":{"control_groups":{"single":simulated(0.0)},"deployment":{"mode":"stand_in"},
                "media_address":format!("127.0.0.1:{}", free_loopback_port()?)}
        }),
    )?;
    let mut server = server_command(&checkout, directory.path(), &configuration)
        .env(
            "RUA_WORKSPACE_DATABASE",
            directory.path().join("catalog.sqlite3"),
        )
        .spawn()?;
    let mut output = BufReader::new(server.stderr.take().unwrap()).lines();
    let origin = tls::wait_for_http_address(&mut output).await?;
    Ok((server, origin))
}

async fn run_gripper_job(
    client: &hebbian_rua::RuaClient,
    control_group: &str,
) -> anyhow::Result<hebbian_contracts::JobRun> {
    use hebbian_contracts::{ControlGroupCommand, Job, JobStep};
    use hebbian_rua::JobSubmissionOptions;
    let state = client.get_state().await?;
    let expected_revisions = state
        .control_groups
        .into_iter()
        .map(|sample| (sample.control_group, sample.revision))
        .collect();
    let job = Job {
        steps: vec![JobStep::single(
            control_group,
            ControlGroupCommand::Gripper {
                gripper_opening: 0.5,
                max_joint_speed: None,
            },
        )],
    };
    let job = client
        .start_job_execution_with(
            job,
            "Place the simulated gripper halfway".into(),
            JobSubmissionOptions {
                expected_revisions,
                ..Default::default()
            },
        )
        .await?;
    Ok(job.wait().await?)
}
