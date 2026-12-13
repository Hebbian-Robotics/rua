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

use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use hebbian_contracts::{ArmMode, Command as ArmCommand, Event};
use hebbian_rua_controller::controller_transport::ControllerConnection;
use hebbian_rua_controller::controller_transport::{
    ControllerAnswer, ControllerEvent, ControllerMessage, ControllerRequest, ControllerRequestId,
};
use hebbian_rua_server::controller_process::{ControllerLaunch, ControllerProcess, PlantSelection};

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
            "--arm",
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
        let mut configuration = json!({"arms": {}, "controllers": {}});
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"));
        command
            .current_dir(directory.path())
            .env_clear()
            .env("HOME", directory.path())
            .args([
                "serve",
                "--config",
                "server.json",
                "--http-address",
                "127.0.0.1:0",
            ])
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if managed {
            configuration["api_groups"] = json!({});
            command
                .env("RUA_MANAGEMENT_TOKEN", uuid::Uuid::new_v4().to_string())
                .env("RUA_REQUIRE_CONTROLLER_MEMBERSHIP", "true")
                .args(["--configuration-directory", "configurations"]);
        }
        std::fs::write(
            directory.path().join("server.json"),
            serde_json::to_vec(&configuration)?,
        )?;
        let mut server = command.spawn()?;
        let mut output = BufReader::new(server.stderr.take().unwrap()).lines();
        let root = tls::wait_for_http_address(&mut output).await?;
        let health = client
            .get(format!("{root}/health"))
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(health.json::<Value>().await?, json!({"status":"ok"}));
        for resource in ["controllers", "arms"] {
            let response = client.get(format!("{root}/v1/{resource}")).send().await?;
            if managed {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            } else {
                assert_eq!(
                    response.error_for_status()?.json::<Value>().await?,
                    json!([])
                );
            }
        }
        assert_eq!(
            client
                .get(format!("{root}/v1/controllers/main/state"))
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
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
    let config = directory.path().join("server.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&json!({
            "arms": {"left": {"profile": "so101-sim-only-no-real-arm", "profile_arm": "arm"}},
            "controllers": {"main": {"arms": ["left"], "deployment": {"mode": "stand_in"}}}
        }))?,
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
        let assignments_url = format!("{root}/v1/arm-assignments");
        let workspaces: Value = client
            .get(&workspaces_url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let assigned: Value = client
            .get(&assignments_url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(assigned["arms"][0]["id"], "left");
        if let Some(expected) = &workspace {
            assert_eq!(&assigned["arms"][0]["workspace_id"], expected);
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
            assert_eq!(
                assigned["arms"][0]["workspace_id"],
                workspaces["workspaces"][0]["workspace"]["id"]
            );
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
            let destination = format!("{workspaces_url}/{id}/arms");
            let invalid = client
                .post(&destination)
                .json(&json!({"arm_id": "missing"}))
                .send()
                .await?;
            assert_eq!(invalid.status(), StatusCode::NOT_FOUND);
            let assigned = client
                .post(&destination)
                .json(&json!({"arm_id": "left"}))
                .send()
                .await?;
            assert_eq!(assigned.status(), StatusCode::OK);
            verify_workspace_dashboard(&client, &root).await?;
            workspace = Some(created["workspace_id"].clone());
        }
        server.kill().await?;
    }
    Ok(())
}

async fn verify_workspace_dashboard(client: &reqwest::Client, root: &str) -> anyhow::Result<()> {
    use reqwest::StatusCode;

    let dashboard_url = format!("{root}/workspaces");
    let browser_write = client
        .post(&dashboard_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Origin", root)
        .body("name=Unexpected")
        .send()
        .await?;
    assert_eq!(browser_write.status(), StatusCode::METHOD_NOT_ALLOWED);
    let page = client
        .get(&dashboard_url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(page.contains("<h2>Lab</h2><ul role=\"list\"><li class=\"arm\">"));
    assert!(!page.contains("Create workspace"));
    assert!(!page.contains("Move arm"));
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
    let config = directory.path().join("server.json");
    let identity_config = directory.path().join("oidc.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&json!({
            "arms": {
                "left": {"profile": "so101-sim-only-no-real-arm", "profile_arm": "arm",
                    "base_pose": {"position_meters": [0.0, 0.2, 0.0], "yaw_radians": 0.0}},
                "right": {"profile": "so101-sim-only-no-real-arm", "profile_arm": "arm",
                    "base_pose": {"position_meters": [0.0, -0.2, 0.0], "yaw_radians": 0.0}}
            },
            "controllers": {"main": {"arms": ["left", "right"], "deployment": {"mode": "stand_in"}}}
        }))?,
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
            StatusCode::NOT_FOUND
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
    let assignments = format!("{root}/v1/arm-assignments");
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
    let right_members = assign_right_arm_to_new_workspace(client, &workspaces).await?;
    let members = format!("{workspaces}/{default}/members");
    let get_arms = || client.get(&assignments).bearer_auth("teammate").send();
    assert_eq!(
        get_arms()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?,
        json!({"arms":[]})
    );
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
        get_arms()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?["arms"][0]["id"],
        "left"
    );
    assert_eq!(
        client
            .post(format!("{workspaces}/{default}/arms"))
            .bearer_auth("teammate")
            .json(&json!({"arm_id":"left"}))
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    verify_shared_discovery(client, root, &["left"], false).await?;
    set_test_membership(client, &right_members, "member").await?;
    verify_shared_discovery(client, root, &["left", "right"], false).await?;
    client
        .post(format!("{workspaces}/{default}/arms"))
        .bearer_auth("operator")
        .json(&json!({"arm_id":"right"}))
        .send()
        .await?
        .error_for_status()?;
    verify_shared_discovery(client, root, &["left", "right"], true).await?;
    set_test_membership(client, &right_members, "remove").await?;
    set_test_membership(client, &members, "remove").await?;
    assert_eq!(
        get_arms()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?,
        json!({"arms":[]})
    );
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

async fn assign_right_arm_to_new_workspace(
    client: &reqwest::Client,
    workspaces: &str,
) -> anyhow::Result<String> {
    use serde_json::{Value, json};
    let created: Value = client
        .post(workspaces)
        .bearer_auth("operator")
        .json(&json!({"name": "Right arm lab"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let workspace = created["workspace_id"].as_str().unwrap();
    client
        .post(format!("{workspaces}/{workspace}/arms"))
        .bearer_auth("operator")
        .json(&json!({"arm_id": "right"}))
        .send()
        .await?
        .error_for_status()?;
    Ok(format!("{workspaces}/{workspace}/members"))
}

async fn verify_shared_discovery(
    client: &reqwest::Client,
    root: &str,
    visible_arms: &[&str],
    coordinated: bool,
) -> anyhow::Result<()> {
    use reqwest::StatusCode;
    use serde_json::{Value, json};
    let controllers = if coordinated {
        json!([{"id":"main","arm_ids":["left","right"]}])
    } else {
        json!([])
    };
    let arms: Vec<_> = visible_arms
        .iter()
        .map(|id| json!({"id":id,"controller_id":"main"}))
        .collect();
    for (path, expected) in [("/v1/controllers", controllers), ("/v1/arms", json!(arms))] {
        let response = client
            .get(format!("{root}{path}"))
            .header("x-rua-client-ip", "192.0.2.2")
            .bearer_auth("teammate")
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(response, expected);
    }
    let controller = client
        .get(format!("{root}/v1/controllers/main/state"))
        .header("x-rua-client-ip", "192.0.2.2")
        .bearer_auth("teammate")
        .send()
        .await?;
    assert_eq!(
        controller.status(),
        if coordinated {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        }
    );
    for arm in ["left", "right"] {
        let feedback = client
            .get(format!("{root}/v1/arms/{arm}/state"))
            .header("x-rua-client-ip", "192.0.2.2")
            .bearer_auth("teammate")
            .send()
            .await?;
        let expected = if visible_arms.contains(&arm) {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(feedback.status(), expected);
    }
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
    let source = directory.path().join("server.json");
    let arm = |offset: f64| {
        serde_json::json!({
            "profile":"so101-sim-only-no-real-arm", "profile_arm":"arm",
            "base_pose":{"position_meters":[0.0,offset,0.0], "yaw_radians":0.0}
        })
    };
    let setup = serde_json::json!({
        "arms":{"left":arm(0.2),"right":arm(-0.2)},
        "controllers":{"pair":{
            "arms":["left","right"],
            "deployment":{
                "mode":"remote","address":"127.0.0.1:8793",
                "credential_env":"RUA_CHECK_SETUP_UNSET_CREDENTIAL",
                "pairing_code_file":"pairing", "tls_certificate":"unused.pem", "tls_key":"unused.key"
            }
        }},
        "api_groups":{"pair":{"media_address":"127.0.0.1:8871","usb_cameras":{"wrist":"/dev/not-attached"}}}
    });
    std::fs::write(&source, serde_json::to_vec(&setup)?)?;
    let check = Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"))
        .current_dir(directory.path())
        .env_remove("RUA_CHECK_SETUP_UNSET_CREDENTIAL")
        .args(["check-setup", "--profile-directory"])
        .arg(root.join("robots"))
        .arg("--config")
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
    assert_eq!(group.arms.len(), 2);
    assert!(group.cameras.contains_key("wrist"));
    assert_eq!(directory.path().read_dir()?.count(), 1);
    Ok(())
}

#[test]
fn simulated_controller_runs_in_a_child_and_exits_when_server_disconnects() {
    let executable = env!("CARGO_BIN_EXE_hebbian-rua-server");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temporary = tempfile::tempdir().unwrap();
    let config_path = write_simulated_config(root, temporary.path());
    let child = ControllerProcess::start(&ControllerLaunch {
        executable: executable.into(),
        arms: vec![("arm".into(), config_path)],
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
        if matches!(server.receive_message(instance).unwrap(), ControllerMessage::Event(ControllerEvent { event, .. }) if matches!(*event, Event::State(ref sample) if sample.mode == ArmMode::Disabled))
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
                arm: "arm".into(),
                request: ControllerRequest::Submit {
                    command: Box::new(ArmCommand::Enable),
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
            ControllerMessage::Event(ControllerEvent { event, .. }) if matches!(*event, Event::State(ref sample) if sample.mode == ArmMode::Holding) =>
            {
                enabled = true;
            }
            _ => {}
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
            r#""$1" controller --server-pid "$$" --server-endpoint "$2" --instance "$3" --arm "$4" --socket-directory "$5" & echo $!; wait"#,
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
                "--arm",
            ])
            .arg(format!("arm={}", config_path.display()))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains("Arm arm"), "{stderr}");
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
}

#[test]
fn incompatible_simulator_arms_fail_before_opening_plant_sockets() {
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
                "--arm",
            ])
            .arg(format!("left={}", left_path.display()))
            .arg("--arm")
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
async fn losing_one_controller_group_preserves_motion_authority_for_the_other()
-> Result<(), Box<dyn std::error::Error>> {
    use hebbian_contracts::PreviewPose;
    use hebbian_rua::RuaClient;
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
        let http = reqwest::Client::new();
        let statuses = || async {
            http.get(format!("{address}/controllers"))
                .send()
                .await?
                .error_for_status()?
                .json::<serde_json::Value>()
                .await
        };
        loop {
            let current = statuses().await?;
            if current["stand_in"]["phase"] == "online"
                && current["simulation"]["phase"] == "online"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let client = RuaClient::connect(&address).await?;
        verify_shared_runtime_discovery(&client).await?;
        verify_grouped_server_job(&client, &http, &address).await?;
        let state = client.get_state().await?;
        let right = state
            .arms
            .iter()
            .find(|arm| arm.arm == "right")
            .ok_or("missing right arm")?;
        let pose = PreviewPose {
            position: right
                .tool
                .as_ref()
                .ok_or("missing right tool pose")?
                .position,
            orientation: None,
            max_joint_speed: None,
            max_joint_acceleration: None,
            max_joint_jerk: None,
        };
        let preview = client
            .preview_pose_candidates("right", vec![(None, pose.clone())])
            .await?;
        assert!(matches!(
            preview[0].answer,
            hebbian_contracts::PreviewAnswer::Projected { .. }
        ));
        let missing = http
            .get(format!("{address}/controllers/missing"))
            .send()
            .await?;
        assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
        let error: serde_json::Value = missing.json().await?;
        assert_eq!(error["detail"], "Unknown controller group");
        simulator.abort();
        let _ = simulator.await;
        loop {
            let current = statuses().await?;
            assert_eq!(current["stand_in"]["phase"], "online");
            if current["simulation"]["phase"] == "unavailable" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        client.enable("left").await?;
        assert!(client.enable("right").await.is_err());
        verify_preview_refuses_disconnected_arm(&client, "right", pose).await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(15), exercise).await;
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

async fn verify_preview_refuses_disconnected_arm(
    client: &hebbian_rua::RuaClient,
    arm: &str,
    pose: hebbian_contracts::PreviewPose,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let state = client.get_state().await?;
        if state
            .arms
            .iter()
            .any(|entry| entry.arm == arm && entry.sampled_unix_nano.is_none())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let preview = client
        .preview_pose_candidates(arm, vec![(None, pose)])
        .await?;
    assert!(
        matches!(&preview[0].answer, hebbian_contracts::PreviewAnswer::Refused {
            reason: hebbian_contracts::RejectionReason::ArmBusy,
            detail,
        } if detail == "No fresh feedback from the arm"),
        "offline arm preview returned {preview:?}"
    );
    Ok(())
}

async fn verify_shared_runtime_discovery(client: &hebbian_rua::RuaClient) -> anyhow::Result<()> {
    let workspace = client.list_workspaces().await?.workspaces.remove(0);
    let robots = client
        .list_workspace_robots(&workspace.workspace.id)
        .await?;
    assert_eq!(robots.len(), 2);
    assert!(robots.iter().all(|robot| robot.shared_runtime));
    Ok(())
}

async fn verify_grouped_server_job(
    client: &hebbian_rua::RuaClient,
    http: &reqwest::Client,
    address: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use hebbian_contracts::{ArmCommand, Job, JobRunPhase, JobStep};

    client.enable("left").await?;
    client.enable("right").await?;
    let state = client.get_state().await?;
    let job = Job {
        steps: ["left", "right"]
            .into_iter()
            .map(|arm| {
                JobStep::single(
                    arm,
                    ArmCommand::Gripper {
                        gripper_opening: 0.5,
                        max_joint_speed: None,
                    },
                )
            })
            .collect(),
    };
    let expected_revisions = state
        .arms
        .into_iter()
        .map(|arm| (arm.arm, arm.revision))
        .collect();
    let mut invalid_job = job.clone();
    let right_action = invalid_job.steps[1].arms["right"].clone();
    invalid_job.steps[1]
        .arms
        .insert("left".into(), right_action);
    let diagnostics = compile_job_diagnostics(http, address, &invalid_job).await?;
    let cross_controller = diagnostics
        .iter()
        .find(|diagnostic| {
            diagnostic
                .detail
                .contains("must use arms on one controller")
        })
        .ok_or("expected a cross-controller diagnostic")?;
    assert_eq!(cross_controller.step, Some(1));
    assert_eq!(cross_controller.arm.as_deref(), Some("right"));
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic
            .detail
            .contains("Moving a jaw requires its own step")
    }));

    let request_id = uuid::Uuid::new_v4();
    let error = client
        .start_job_execution_with(
            invalid_job,
            "Reject a cross-controller step".into(),
            hebbian_rua::JobSubmissionOptions {
                operation_id: Some(request_id),
                ..Default::default()
            },
        )
        .await
        .err()
        .ok_or("cross-controller job unexpectedly started")?;
    assert!(
        error
            .to_string()
            .contains("must use arms on one controller")
    );

    let trace = client
        .inspect_execution_trace(&request_id.to_string())
        .await?;
    assert!(trace.run.is_none(), "invalid job acquired a run: {trace:?}");
    assert!(trace.compilation.is_none() && trace.rejection.is_some());

    verify_oversized_job_rejection(http, address, &job).await?;

    let run = client
        .start_job_execution_with(
            job,
            "Verify sequential steps on separate controllers".into(),
            hebbian_rua::JobSubmissionOptions {
                expected_revisions,
                ..Default::default()
            },
        )
        .await?
        .wait()
        .await?;
    assert_eq!(run.phase, JobRunPhase::Completed);
    assert_eq!(run.steps[0][0].arm, "left");
    assert_eq!(run.steps[1][0].arm, "right");
    client.disable("left").await?;
    Ok(())
}

async fn verify_oversized_job_rejection(
    http: &reqwest::Client,
    address: &str,
    job: &hebbian_contracts::Job,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut oversized_job = job.clone();
    oversized_job
        .steps
        .resize(1025, oversized_job.steps[0].clone());
    let right_action = job.steps[1].arms["right"].clone();
    oversized_job.steps[1024]
        .arms
        .insert("right".into(), right_action);
    let diagnostics = compile_job_diagnostics(http, address, &oversized_job).await?;
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.step.is_none()
            && diagnostic.arm.is_none()
            && diagnostic.detail == "A job may contain at most 1024 steps"
    }));
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.step == Some(1024)
            && diagnostic
                .detail
                .contains("must use arms on one controller")
    }));
    Ok(())
}

async fn compile_job_diagnostics(
    http: &reqwest::Client,
    address: &str,
    job: &hebbian_contracts::Job,
) -> Result<Vec<hebbian_contracts::CompilationDiagnostic>, Box<dyn std::error::Error>> {
    use hebbian_contracts::CompilationOutcome;

    let outcome = http
        .post(format!("{address}/jobs/compile"))
        .json(job)
        .send()
        .await?
        .error_for_status()?
        .json::<CompilationOutcome>()
        .await?;
    let CompilationOutcome::Rejected { diagnostics } = outcome else {
        return Err("the compiler accepted an invalid job".into());
    };
    Ok(diagnostics)
}

fn launch_grouped_server(
    root: &Path,
    directory: &Path,
) -> Result<tokio::process::Child, Box<dyn std::error::Error>> {
    let server_config = directory.join("server.json");
    std::fs::write(
        directory.join("right.toml"),
        "extends = \"so101-sim-only-no-real-arm\"\n[control]\nfrequency_hertz = 25\n",
    )?;
    std::fs::write(
        &server_config,
        serde_json::to_vec(&serde_json::json!({
            "arms": {
                "left": {"profile": "so101-sim-only-no-real-arm", "profile_arm": "arm"},
                "right": {"profile": "right.toml", "profile_arm": "arm"}
            },
            "controllers": {
                "stand_in": {"arms": ["left"], "deployment": {"mode": "stand_in"}},
                "simulation": {"arms": ["right"], "deployment": {"mode": "simulator"}}
            }
        }))?,
    )?;
    launch_server(root, directory, &server_config)
}

fn launch_server(
    root: &Path,
    directory: &Path,
    server_config: &Path,
) -> Result<tokio::process::Child, Box<dyn std::error::Error>> {
    Ok(server_command(root, directory, server_config).spawn()?)
}

pub(super) fn server_command(
    root: &Path,
    directory: &Path,
    server_config: &Path,
) -> tokio::process::Command {
    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"));
    server
        .current_dir(root)
        .args(["serve", "--profile-directory"])
        .arg(root.join("robots"))
        .arg("--config")
        .arg(server_config)
        .arg("--work-directory")
        .arg(directory.join("work"))
        .arg("--trace-directory")
        .arg(directory.join("traces"))
        .arg("--recordings-directory")
        .arg(directory.join("recordings"))
        .args([
            "--local-only-no-remote-cameras",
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
    let arm: serde_json::Value =
        serde_json::from_slice(&std::fs::read(work_directory.join("right.json"))?)?;
    let joint_count = usize::try_from(arm["joint_count"].as_u64().ok_or("missing joint count")?)?;
    let mut state = serde_json::json!({
        "positions": vec![0.0; joint_count], "velocities": vec![0.0; joint_count],
        "efforts": vec![0.0; joint_count], "gripper_angle": 0.0,
    });
    let hello = serde_json::json!({
        "protocol_version": 1, "joint_names": arm["driven_joints"], "state": state,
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
    use hebbian_contracts::{ArmCommand, ExecutionFailure, Job, JobRunPhase, JobStep, MoveGoal};
    let motion = client
        .run_job(
            Job {
                steps: vec![JobStep::single(
                    "arm",
                    ArmCommand::Move {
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
                )],
            },
            "Verify observation-only operation".into(),
        )
        .await?;
    assert!(
        matches!(
            motion.phase,
            JobRunPhase::Stopped {
                failure: ExecutionFailure::Preparation {
                    reason: hebbian_contracts::RejectionReason::NotEnabled,
                    ..
                } | ExecutionFailure::Admission {
                    reason: hebbian_contracts::RejectionReason::NotEnabled,
                    ..
                }
            }
        ),
        "{motion:?}"
    );
    Ok(())
}

#[tokio::test]
async fn an_observation_only_backend_publishes_feedback_and_refuses_enable()
-> Result<(), Box<dyn std::error::Error>> {
    use hebbian_rua::RuaClient;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let temporary = tempfile::tempdir()?;
    let example = root.join("examples/observation_only/server.json");
    let mut server = launch_server(root, temporary.path(), &example)?;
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
            if let Some(arm) = state
                .arms
                .into_iter()
                .find(|arm| arm.sampled_unix_nano.is_some())
            {
                break arm;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(initial.mode, ArmMode::Disabled);
        assert_eq!(initial.measured_joints, [0.1, -0.4, 0.5, 0.0, 0.0]);
        let refusal = client.enable("arm").await.unwrap_err();
        assert!(
            refusal.to_string().contains("observation-only"),
            "{refusal}"
        );
        verify_observation_only_job_refusal(&client).await?;
        let state = client.get_state().await?;
        let arm = &state.arms[0];
        assert_eq!(arm.mode, ArmMode::Disabled);
        assert_eq!(arm.measured_joints, initial.measured_joints);
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let result = tokio::time::timeout(Duration::from_secs(10), exercise).await;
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
async fn workspace_robots_keep_independent_reservations_and_stable_addresses() -> anyhow::Result<()>
{
    use hebbian_contracts::{
        ArmMode, JobRunPhase, RobotReadiness, RobotReservation, SetRobotAliasRequest,
    };
    use hebbian_rua::{ConnectOptions, RuaClient};
    let directory = tempfile::tempdir()?;
    let (mut server, origin) = start_robot_lab(&directory).await?;
    let connect = |server: String| {
        RuaClient::open(ConnectOptions {
            server,
            ..Default::default()
        })
    };
    let directory_client = connect(origin.clone())?;
    let workspace_id = directory_client
        .list_workspaces()
        .await?
        .workspaces
        .remove(0)
        .workspace
        .id;
    let discover = || directory_client.list_workspace_robots(&workspace_id);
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
    let pair = robots.iter().find(|robot| robot.arms.len() == 2).unwrap();
    let single = robots.iter().find(|robot| robot.arms.len() == 1).unwrap();
    assert_ne!(pair.id, single.id);
    assert_eq!(pair.controller_id, "pair");
    assert!(pair.arms.iter().all(|arm| {
        arm.capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.has_gripper)
    }));
    directory_client
        .set_robot_alias(
            &workspace_id,
            &pair.id,
            &SetRobotAliasRequest {
                alias: "bench".into(),
            },
        )
        .await?;
    let pair_client = connect(format!("{origin}/v1/controllers/{}", pair.controller_id))?;
    let solo_client = connect(format!("{origin}/v1/controllers/{}", single.controller_id))?;
    pair_client.enable("left").await?;
    pair_client.enable("right").await?;
    solo_client.enable("single").await?;
    let ready = discover().await?;
    assert_eq!(ready[0].alias.as_deref(), Some("bench"));
    assert_eq!(ready[0].id, pair.id);
    assert!(
        ready
            .iter()
            .all(|robot| robot.readiness == RobotReadiness::Ready
                && robot.reservation == RobotReservation::Available
                && robot.arms.iter().all(|arm| arm.feedback_fresh)),
        "{ready:?}"
    );
    let (left_run, solo_run) = tokio::try_join!(
        run_gripper_job(&pair_client, "left"),
        run_gripper_job(&solo_client, "single")
    )?;
    assert_eq!(left_run.phase, JobRunPhase::Completed);
    assert_eq!(solo_run.phase, JobRunPhase::Completed);
    assert_eq!(left_run.steps[0][0].arm, "left");
    assert_eq!(solo_run.steps[0][0].arm, "single");
    pair_client.disable("left").await?;
    assert_eq!(
        solo_client.get_state().await?.arms[0].mode,
        ArmMode::Holding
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
    let configuration = directory.path().join("server.json");
    let simulated = |offset: f64| {
        json!({"profile": "so101-sim-only-no-real-arm", "profile_arm": "arm",
        "base_pose": {"position_meters":[0.0,offset,0.0], "yaw_radians":0.0}})
    };
    std::fs::write(
        &configuration,
        serde_json::to_vec(&json!({
            "arms":{"left":simulated(0.2),"right":simulated(-0.2),"single":simulated(0.0)},
            "controllers":{
                "pair":{"arms":["left","right"],"deployment":{"mode":"stand_in"}},
                "solo":{"arms":["single"],"deployment":{"mode":"stand_in"}}
            },
            "api_groups":{"pair":{"media_address":"127.0.0.1:8781"},"solo":{"media_address":"127.0.0.1:8782"}}
        }))?,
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
    arm: &str,
) -> anyhow::Result<hebbian_contracts::JobRun> {
    use hebbian_contracts::{ArmCommand, Job, JobStep};
    use hebbian_rua::JobSubmissionOptions;
    let state = client.get_state().await?;
    let expected_revisions = state
        .arms
        .into_iter()
        .map(|arm| (arm.arm, arm.revision))
        .collect();
    let job = Job {
        steps: vec![JobStep::single(
            arm,
            ArmCommand::Gripper {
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
