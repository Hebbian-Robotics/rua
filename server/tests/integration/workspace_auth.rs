#![allow(
    clippy::unwrap_used,
    reason = "Fixtures and their expected response fields must exist"
)]

use anyhow::Context;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{Form, Json, Router, routing};
use reqwest::{Client, StatusCode};
use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, BufReader};

const API_ORIGIN: &str = "https://api.rua.example";

#[tokio::test]
async fn a_custom_catalog_requires_a_server_extension() -> anyhow::Result<()> {
    let instance = tempfile::tempdir()?;
    let database_path = instance.path().join("rua.sqlite3");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let output =
        super::controller_process::server_command(&checkout, instance.path(), &database_path)
            .env("RUA_WORKSPACE_CATALOG", "external")
            .output()
            .await?;
    assert!(!output.status.success());
    assert!(!database_path.exists());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("This server launcher only supports the built-in workspace catalog")
    );
    Ok(())
}

#[tokio::test]
async fn account_tokens_enforce_scope_and_revoke_control() -> anyhow::Result<()> {
    exercise_workspace_auth(Scenario::AccountTokens).await
}

#[tokio::test]
async fn shared_routes_coexist_with_protected_controller_management() -> anyhow::Result<()> {
    exercise_workspace_auth(Scenario::ControllerMembershipRequired).await
}

#[tokio::test]
async fn retiring_a_robot_closes_its_stream_without_revoking_membership() -> anyhow::Result<()> {
    exercise_workspace_auth(Scenario::RobotRetirement).await
}

#[tokio::test]
async fn only_the_enrolling_workspace_admin_can_retry_an_unpaired_robot() -> anyhow::Result<()> {
    exercise_workspace_auth(Scenario::Enrollment).await
}

enum Scenario {
    Enrollment,
    AccountTokens,
    ControllerMembershipRequired,
    RobotRetirement,
}

async fn exercise_workspace_auth(scenario: Scenario) -> anyhow::Result<()> {
    let introspection = Arc::new(IntrospectionGate::default());
    let (fixture, expiration) = identity_provider(introspection.clone()).await?;
    let instance = tempfile::tempdir()?;
    let database_path = instance.path().join("rua.sqlite3");
    let provider_config = instance.path().join("oidc.json");
    if !matches!(scenario, Scenario::Enrollment) {
        super::controller_records::write(
            &database_path,
            &json!({"main": {"deployment": {"mode": "stand_in"},
            "control_groups": {"left": super::controller_records::simulated_control_group(None)}}}),
        )?;
    }
    std::fs::write(
        &provider_config,
        serde_json::to_vec(&json!({
            "api_url": API_ORIGIN,
            "issuer": fixture,
            "audience": "rua-api",
            "cli_client_id": "rua-native",
            "introspection_url": format!("{fixture}/introspect"),
            "introspection_client_id": "rua-server",
            "client_ip_header": "x-rua-client-ip",
            "operator_subject": "operator",
            "browser_client_id": "retired-client",
            "browser_url": "https://rua.example"
        }))?,
    )?;
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut command =
        super::controller_process::server_command(&checkout, instance.path(), &database_path);
    if !matches!(scenario, Scenario::AccountTokens) {
        command.env(
            "RUA_MANAGEMENT_TOKEN",
            "management-fixture-token-for-local-tests",
        );
    }
    if matches!(scenario, Scenario::Enrollment) {
        super::controller_records::configure_enrollment(&mut command, instance.path(), &checkout)
            .await?;
    }
    if matches!(scenario, Scenario::ControllerMembershipRequired) {
        command.env("RUA_REQUIRE_CONTROLLER_MEMBERSHIP", "true");
    }
    let mut server = command
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://127.0.0.1:1/v1/traces",
        )
        .env("OTEL_TRACES_SAMPLER", "always_on")
        .env("RUA_WORKSPACE_OIDC_CONFIG", &provider_config)
        .env("RUA_WORKSPACE_INTROSPECTION_SECRET", "introspection-secret")
        .spawn()?;
    let mut output = BufReader::new(server.stderr.take().unwrap()).lines();
    let base = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = output.next_line().await? {
            if let Some(base) = line.strip_prefix("HTTP on ") {
                return Ok(base.to_owned());
            }
            eprintln!("{line}");
        }
        anyhow::bail!("Server did not announce its address")
    })
    .await??;

    if !matches!(scenario, Scenario::Enrollment) {
        super::controller_process::run_controller_service(instance.path(), "main");
    }
    let client = workspace_client("192.0.2.55")?;
    match scenario {
        Scenario::Enrollment => {
            assert!(
                !instance
                    .path()
                    .join("work/controllers/enrollment-preview")
                    .exists()
            );
            verify_enrollment(&client, &base, &database_path).await?;
        }
        Scenario::ControllerMembershipRequired => verify_management_auth(&base).await?,
        Scenario::RobotRetirement => {
            verify_robot_retirement(&client, &base, &introspection).await?;
        }
        Scenario::AccountTokens => {
            let workspace_id = add_workspace_member(&client, &base).await?;
            verify_account_token_api(&client, &base, &workspace_id, &fixture, expiration).await?;
            verify_revoked_control_token_cancels_job(&client, &base).await?;
            verify_mcp_robot_control(&client, &base, &workspace_id).await?;
        }
    }
    server.kill().await?;
    Ok(())
}

async fn verify_enrollment(
    client: &Client,
    base: &str,
    database_path: &Path,
) -> anyhow::Result<()> {
    let workspace: serde_json::Value = client
        .post(format!("{base}/v1/workspaces"))
        .bearer_auth("operator-cli")
        .json(&json!({"name": "Lab"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let workspace_id = workspace["workspace_id"]
        .as_str()
        .context("Missing workspace ID")?;
    let enroll = |token: &str, name: &str, request_id: uuid::Uuid| {
        client
            .post(format!("{base}/v1/robot-enrollments"))
            .bearer_auth(token)
            .json(&json!({"name":name, "workspace_id":workspace_id, "request_id":request_id}))
            .send()
    };
    let request = uuid::Uuid::new_v4();
    let teammate = "teammate-cli";
    set_workspace_member(client, base, workspace_id, "member").await?;
    assert_eq!(
        enroll(teammate, "bench", request).await?.status(),
        StatusCode::FORBIDDEN
    );
    set_workspace_member(client, base, workspace_id, "admin").await?;
    assert_eq!(
        enroll(teammate, &uuid::Uuid::new_v4().to_string(), request)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    // INVARIANT: Failed provisioning leaves the name and only listener free
    // for another enrollment, even if its request ID is different.
    let database = rusqlite::Connection::open(database_path)?;
    database.execute_batch(
        "CREATE TRIGGER refuse_controller BEFORE INSERT ON rua_controllers
         BEGIN SELECT RAISE(ABORT, 'Controller write failed'); END;",
    )?;
    assert_eq!(
        enroll(teammate, "bench", uuid::Uuid::new_v4())
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    database.execute("DROP TRIGGER refuse_controller", [])?;
    drop(database);
    let response = enroll(teammate, "bench", request)
        .await?
        .error_for_status()?;
    assert_eq!(response.headers()["cache-control"], "no-store");
    let first = response
        .json::<hebbian_contracts::RobotEnrollment>()
        .await?;
    assert_eq!(first.endpoint, "https://bench.example");
    let retry = enroll(teammate, "bench", request)
        .await?
        .error_for_status()?
        .json::<hebbian_contracts::RobotEnrollment>()
        .await?;
    anyhow::ensure!(
        first.pairing_code == retry.pairing_code,
        "Retry changed the code"
    );
    assert_eq!(
        enroll("operator-cli", "bench", request).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        enroll(teammate, "bench", uuid::Uuid::new_v4())
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    set_workspace_member(client, base, workspace_id, "member").await?;
    assert_eq!(
        enroll(teammate, "bench", request).await?.status(),
        StatusCode::FORBIDDEN
    );
    let robots = client
        .get(format!("{base}/v1/robots"))
        .bearer_auth(teammate)
        .send()
        .await?
        .error_for_status()?
        .json::<Vec<hebbian_contracts::Robot>>()
        .await?;
    assert_eq!(robots.len(), 1);
    assert_eq!(robots[0].workspace_id, workspace_id);
    assert_eq!(robots[0].location_name.as_deref(), Some("bench"));
    Ok(())
}

async fn verify_robot_retirement(
    client: &Client,
    base: &str,
    introspection: &IntrospectionGate,
) -> anyhow::Result<()> {
    use hebbian_rua::configuration::{ConfigurationClient, Confirmations};

    let workspace_id = add_workspace_member(client, base).await?;
    let token = "teammate-cli";
    let robot = robot_url(client, base, token).await?;
    let controller =
        ConfigurationClient::new(base, "main", "management-fixture-token-for-local-tests")?;
    let mut configuration = controller.read().await?.configuration;
    configuration
        .control_groups
        .get_mut("left")
        .context("Missing left arm")?
        .base_pose = Some(hebbian_contracts::BasePose {
        position_meters: [0.0, 0.35, 0.0],
        yaw_radians: 0.0,
    });
    let plan = controller.plan(configuration).await?;
    let mut events = open_controller_events(client, &robot, token).await?;
    // WHY: A layout change also stops the old event producer. Retire the robot during
    // revalidation so producer shutdown alone cannot make this check pass.
    let pause = introspection.resume.lock().await;
    tokio::time::timeout(Duration::from_secs(6), introspection.waiting.notified()).await?;
    controller
        .apply(&plan, Confirmations { cameras: true }, None)
        .await?;

    drop(pause);
    // WHY: A retired robot must close the stream before the temporary failure retry deadline.
    tokio::time::timeout(Duration::from_secs(4), async {
        while events.chunk().await?.is_some() {}
        anyhow::Ok(())
    })
    .await
    .context("Retired robot kept its event stream open")??;
    assert_eq!(
        client.get(&robot).bearer_auth(token).send().await?.status(),
        StatusCode::GONE
    );
    let successor = robot_url(client, base, token).await?;
    assert_ne!(successor, robot);
    let current: hebbian_contracts::Robot = client
        .get(successor)
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(current.workspace_id, workspace_id);
    Ok(())
}

async fn add_workspace_member(client: &Client, base: &str) -> anyhow::Result<String> {
    let catalog: hebbian_contracts::WorkspaceMemberships = client
        .get(format!("{base}/v1/workspaces"))
        .bearer_auth("operator-cli")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let workspace_id = &catalog.workspaces[0].workspace.id;
    set_workspace_member(client, base, workspace_id, "admin").await?;
    Ok(workspace_id.clone())
}

async fn set_workspace_member(
    client: &Client,
    base: &str,
    workspace_id: impl std::fmt::Display,
    role: &str,
) -> anyhow::Result<()> {
    client
        .post(format!("{base}/v1/workspaces/{workspace_id}/members"))
        .bearer_auth("operator-cli")
        .json(&json!({"subject": "teammate", "role": role}))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

async fn workspace_assignments(
    client: &Client,
    base: &str,
) -> anyhow::Result<hebbian_contracts::WorkspaceAssignments> {
    Ok(client
        .get(format!("{base}/v1/workspaces/assignments"))
        .bearer_auth("teammate-cli")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn verify_workspace_revocation(
    client: &Client,
    base: &str,
    workspace_id: &str,
    robot: &str,
    token: &str,
) -> anyhow::Result<()> {
    let visible = workspace_assignments(client, base).await?;
    assert!(!visible.control_groups.is_empty());
    assert!(
        visible
            .control_groups
            .iter()
            .all(|control_group| control_group.workspace_id == workspace_id)
    );
    let mut events = open_several_controller_events(robot, token).await?;
    set_workspace_member(client, base, workspace_id, "remove").await?;
    let revoked = workspace_assignments(client, base).await?;
    assert!(revoked.workspaces.is_empty());
    assert!(revoked.control_groups.is_empty());
    tokio::time::timeout(Duration::from_secs(8), async {
        while events.chunk().await?.is_some() {}
        anyhow::Ok(())
    })
    .await??;
    set_workspace_member(client, base, workspace_id, "admin").await?;
    Ok(())
}

async fn verify_route_refusal_isolated(
    client: &Client,
    base: &str,
    endpoint: &str,
    token: &str,
) -> anyhow::Result<()> {
    assert_eq!(
        client
            .get(endpoint)
            .bearer_auth(token)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    client
        .get(format!("{base}/v1/robots"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

async fn verify_account_token_api(
    client: &Client,
    base: &str,
    workspace_id: &str,
    issuer: &str,
    expiration: u64,
) -> anyhow::Result<()> {
    let endpoint = format!("{base}/v1/account/api-tokens");
    let input = json!({"label": "SDK automation", "scope": "read"});
    let created = client
        .post(&endpoint)
        .bearer_auth("teammate-cli")
        .json(&input)
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(created.headers()["cache-control"], "no-store");
    let created: hebbian_contracts::CreatedAccountToken = created.json().await?;
    verify_route_refusal_isolated(client, base, &endpoint, &created.token).await?;
    for (credential, method) in [
        ("teammate-cli", "session"),
        (created.token.as_str(), "api_token"),
    ] {
        let response = client
            .get(format!("{base}/v1/account"))
            .bearer_auth(credential)
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(response.headers()["cache-control"], "no-store");
        let account: serde_json::Value = response.json().await?;
        assert_eq!(account["subject"], "teammate");
        assert_eq!(account["method"], method);
        assert_eq!(account["issuer"], issuer);
        if method == "session" {
            assert_eq!(account["expires_at"], expiration);
        } else {
            assert_eq!(account["scope"], "read");
        }
        assert!(!account.to_string().contains(credential));
    }
    let listing = client
        .get(&endpoint)
        .bearer_auth("teammate-cli")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(!listing.contains(&created.token));
    let listing: hebbian_contracts::AccountTokens = serde_json::from_str(&listing)?;
    assert_eq!(listing.tokens[0].id, created.id);
    assert_eq!(listing.tokens[0].label, "SDK automation");
    let robot = robot_url(client, base, &created.token).await?;
    verify_mcp_robot_tools(client, base, &robot, &created.token).await?;
    assert_eq!(
        client
            .post(format!("{robot}/commands"))
            .bearer_auth(&created.token)
            .json(&json!({}))
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN,
    );
    verify_workspace_revocation(client, base, workspace_id, &robot, &created.token).await?;
    let workspaces = format!("{base}/v1/workspaces");
    client
        .get(&workspaces)
        .bearer_auth(&created.token)
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(
        client
            .post(&endpoint)
            .bearer_auth(&created.token)
            .json(&input)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
    );
    client
        .delete(format!("{endpoint}/{}", created.id))
        .bearer_auth("teammate-cli")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(
        client
            .get(&workspaces)
            .bearer_auth(&created.token)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
    );
    Ok(())
}

fn mcp_request(
    client: &Client,
    base: &str,
    method: &str,
    params: &serde_json::Value,
) -> reqwest::RequestBuilder {
    client
        .post(format!("{base}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
}

async fn verify_mcp_robot_tools(
    client: &Client,
    base: &str,
    robot: &str,
    read_token: &str,
) -> anyhow::Result<()> {
    let request = |method: &str, params| mcp_request(client, base, method, &params);
    let initialize = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"}
    });
    assert_eq!(
        request("initialize", initialize.clone())
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let send = async |method: &str, params: serde_json::Value| -> anyhow::Result<_> {
        let response: serde_json::Value = request(method, params)
            .bearer_auth(read_token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(response["result"].clone())
    };
    assert_eq!(
        send("initialize", initialize).await?["serverInfo"]["name"],
        "rua"
    );
    let tools = send("tools/list", json!({})).await?;
    let names: Vec<_> = tools["tools"]
        .as_array()
        .context("expected tools")?
        .iter()
        .map(|tool| tool["name"].as_str())
        .collect();
    let expected = hebbian_contracts::McpTool::ALL.map(|tool| Some(tool.name()));
    assert_eq!(names, expected);

    let call = async |name: &str, arguments: serde_json::Value| {
        send("tools/call", json!({"name": name, "arguments": arguments})).await
    };
    let listed = call("list_robots", json!({})).await?;
    let listed: serde_json::Value =
        serde_json::from_str(listed["content"][0]["text"].as_str().unwrap())?;
    let robot_id = robot.rsplit('/').next().unwrap();
    assert_eq!(listed["robots"][0]["id"], robot_id);

    let observed = call("observe_robot", json!({"robot_id": robot_id})).await?;
    assert_ne!(observed["isError"], true, "{observed}");
    let state: serde_json::Value =
        serde_json::from_str(observed["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(state["control_groups"][0]["control_group"], "left");
    assert_eq!(
        state["control_groups"][0]["surface_guard"]["leeway_mm"],
        10.0
    );

    for tool in ["connect_robot", "stop_control_group"] {
        let arguments = match tool {
            "stop_control_group" => json!({"robot_id": robot_id, "control_group": "left"}),
            _ => json!({"robot_id": robot_id}),
        };
        let refused = call(tool, arguments).await?;
        assert_eq!(refused["isError"], true, "{tool} with a read-only token");
    }

    let other = "00000000-0000-4000-8000-000000000001";
    let refused = call("observe_robot", json!({"robot_id": other})).await?;
    assert_eq!(refused["isError"], true);

    let oversized = request("tools/list", json!({"padding": "x".repeat(100_000)}))
        .bearer_auth(read_token)
        .send()
        .await?;
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    verify_revocation_during_mcp_wait(client, base, robot_id).await
}

async fn verify_revocation_during_mcp_wait(
    client: &Client,
    base: &str,
    robot_id: &str,
) -> anyhow::Result<()> {
    let tokens = format!("{base}/v1/account/api-tokens");
    let short_lived: hebbian_contracts::CreatedAccountToken = client
        .post(&tokens)
        .bearer_auth("teammate-cli")
        .json(&json!({"label": "Revoked while waiting", "scope": "read"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let waiting = mcp_request(
        client,
        base,
        "tools/call",
        &json!({"name": "observe_robot",
            "arguments": {"robot_id": robot_id, "wait_seconds": 2}}),
    )
    .bearer_auth(&short_lived.token)
    .send();
    let revoke = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        client
            .delete(format!("{tokens}/{}", short_lived.id))
            .bearer_auth("teammate-cli")
            .send()
            .await
    };
    let (waited, revoked) = tokio::join!(waiting, revoke);
    revoked?.error_for_status()?;
    let waited: serde_json::Value = waited?.error_for_status()?.json().await?;
    assert_eq!(waited["result"]["isError"], true);
    assert_eq!(
        waited["result"]["content"][0]["text"],
        "Access ended during the wait. Sign in again."
    );
    Ok(())
}

async fn verify_mcp_robot_control(
    client: &Client,
    base: &str,
    workspace_id: &str,
) -> anyhow::Result<()> {
    let robot = robot_url(client, base, "teammate-cli").await?;
    let robot_id = robot.rsplit('/').next().unwrap();
    let call = async |name: &str, arguments: serde_json::Value| -> anyhow::Result<(bool, String)> {
        let params = json!({"name": name, "arguments": arguments});
        let response: serde_json::Value = mcp_request(client, base, "tools/call", &params)
            .timeout(Duration::from_secs(60))
            .bearer_auth("teammate-cli")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let result = &response["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .with_context(|| format!("{name} returned {response}"))?;
        Ok((result["isError"] != true, text.to_owned()))
    };
    let unknown = "00000000-0000-4000-8000-000000000001";
    let control_group = |connection: &str| json!({"robot_id": robot_id, "connection_id": connection, "control_group": "left"});
    let gripper_job = |connection: &str, openings: &[f64], speed: f64| {
        let steps: Vec<_> = openings
            .iter()
            .map(|opening| {
                json!({"control_groups": {"left": {"gripper_opening": opening,
                "max_joint_speed_degrees_per_second": speed}}})
            })
            .collect();
        json!({"robot_id": robot_id, "connection_id": connection,
            "purpose": "Verify the gripper", "steps": steps})
    };

    let (accepted, detail) = call("run_job", gripper_job(unknown, &[0.5], 60.0)).await?;
    assert!(
        !accepted && detail.contains("call connect_robot"),
        "{detail}"
    );

    let (connected, connection) = call(
        "connect_robot",
        json!({"robot_id": robot_id, "record": false}),
    )
    .await?;
    assert!(connected, "{connection}");
    let connection: hebbian_contracts::SessionConnection = serde_json::from_str(&connection)?;
    let connection = connection.connection_id.as_str();
    // WHY: The previous scenario leaves the control group powered.
    let target = json!({"robot_id": robot_id, "control_group": "left"});
    let (off, detail) = call("power_off_control_group", target.clone()).await?;
    assert!(off, "{detail}");
    let (powered, detail) = call("power_on_control_group", control_group(connection)).await?;
    assert!(powered, "{detail}");

    let (completed, detail) = call("run_job", gripper_job(connection, &[0.4, 0.6], 60.0)).await?;
    assert!(completed, "{detail}");
    let first_run: serde_json::Value = serde_json::from_str(&detail)?;
    // WHY: Disconnecting an unknown connection succeeds without starting a task.
    let (_, detail) = call(
        "disconnect_robot",
        json!({"robot_id": robot_id, "connection_id": unknown}),
    )
    .await?;
    assert!(detail.contains("disconnected"), "{detail}");

    let long: Vec<f64> = (0..40)
        .map(|step| if step % 2 == 0 { 0.1 } else { 0.9 })
        .collect();
    let (running, id) = call("run_job", gripper_job(connection, &long, 8.0)).await?;
    assert!(running, "{id}");
    let id: serde_json::Value = serde_json::from_str(&id)?;
    let job = json!({"robot_id": robot_id, "job_run_id": id["job_run_id"]});
    let (cancelled, detail) = call("cancel_job", job.clone()).await?;
    assert!(cancelled, "{detail}");
    let (completed, _) = call("get_job", job).await?;
    assert!(!completed, "A cancelled job must not look finished");

    // WHY: One slow move ends while the call waits, after the member is removed.
    let slow_move = gripper_job(connection, &[0.9], 12.0);
    let remove_member = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        set_workspace_member(client, base, workspace_id, "remove").await
    };
    let (waited, removed) = tokio::join!(call("run_job", slow_move), remove_member);
    removed?;
    let (shown, detail) = waited?;
    assert!(!shown && detail.contains("could not be read"), "{detail}");
    set_workspace_member(client, base, workspace_id, "admin").await?;

    let (disconnected, detail) = call(
        "disconnect_robot",
        json!({"robot_id": robot_id, "connection_id": connection}),
    )
    .await?;
    assert!(disconnected, "{detail}");
    end_session(client, &robot).await?;
    for tool in ["stop_control_group", "power_off_control_group"] {
        let (done, detail) = call(tool, target.clone()).await?;
        assert!(done, "{tool} after disconnecting: {detail}");
    }
    verify_mcp_job_trace(client, &robot, &first_run["job_run_id"], connection).await?;
    Ok(())
}

// WHY: The app's calls during the session, including those made without a
// connection id, are recorded under the task its job runs link to. Calls after
// the session ended belong to no task.
async fn verify_mcp_job_trace(
    client: &Client,
    robot: &str,
    job_run_id: &serde_json::Value,
    connection_id: &str,
) -> anyhow::Result<()> {
    use hebbian_contracts::{AgentHistoryPayload, StoredAgentHistoryPayload};
    let matches: hebbian_contracts::HistoryMatches = client
        .post(format!("{robot}/history/search"))
        .bearer_auth("teammate-cli")
        .json(&json!({}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let job = matches
        .jobs
        .iter()
        .find(|job| json!(job.run_id) == *job_run_id)
        .with_context(|| format!("{job_run_id} is not in {matches:?}"))?;
    let task_id = job
        .task_id
        .as_deref()
        .context("The app's job has no task")?;
    // WHY: The refused call with an unknown connection id must not start a task.
    let tasks: Vec<_> = matches
        .tasks
        .iter()
        .map(|task| task.task_id.as_str())
        .collect();
    assert_eq!(tasks, [task_id]);
    let page: hebbian_contracts::AgentHistoryPage = client
        .get(format!("{robot}/history/tasks/{task_id}/events/0"))
        .bearer_auth("teammate-cli")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let recorded = serde_json::to_string(&page)?;
    assert!(
        !recorded.contains(connection_id),
        "History must not hold the connection id: {recorded}"
    );
    let mut tools = Vec::new();
    let mut starts = 0;
    let mut recorded_run = false;
    for stored in page.events {
        match stored.event {
            StoredAgentHistoryPayload::Known(AgentHistoryPayload::TaskStarted { .. }) => {
                starts += 1;
            }
            StoredAgentHistoryPayload::Known(AgentHistoryPayload::AppToolCall {
                tool,
                result,
                ..
            }) => {
                recorded_run |= result[0]["job_run_id"] == *job_run_id;
                tools.push(tool);
            }
            other @ (StoredAgentHistoryPayload::Known(_)
            | StoredAgentHistoryPayload::Unknown(_)) => anyhow::bail!("Unexpected event {other:?}"),
        }
    }
    assert_eq!(starts, 1, "The task must start once");
    // WHY: The refused first call and the session it joined came from the
    // previous scenario. The slow job ended after the member lost access, so its
    // call is not recorded, nor are calls after the session ended.
    assert_eq!(
        tools,
        [
            "run_job",
            "connect_robot",
            "power_off_control_group",
            "power_on_control_group",
            "run_job",
            "disconnect_robot",
            "run_job",
            "cancel_job",
            "get_job",
            "disconnect_robot",
        ]
    );
    assert!(recorded_run, "The run_job call does not name its job");
    Ok(())
}

async fn end_session(client: &Client, robot: &str) -> anyhow::Result<()> {
    let session: hebbian_contracts::RobotSession = client
        .get(format!("{robot}/session"))
        .bearer_auth("teammate-cli")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    client
        .post(format!("{robot}/session/end"))
        .bearer_auth("teammate-cli")
        .json(&json!({"session_id": session.id}))
        .send()
        .await?
        .error_for_status()?;
    for _ in 0..100 {
        let current: hebbian_contracts::RobotSession = client
            .get(format!("{robot}/session"))
            .bearer_auth("teammate-cli")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if matches!(current.phase, hebbian_contracts::SessionPhase::Ended { .. }) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("The session did not end")
}

async fn verify_management_auth(base: &str) -> anyhow::Result<()> {
    let client = workspace_client("192.0.2.5")?;
    let configuration = format!("{base}/v1/controllers/main/configuration");
    let request = || {
        client
            .get(&configuration)
            .header("x-rua-expected-control-groups", r#"["left"]"#)
    };
    assert_eq!(request().send().await?.status(), StatusCode::UNAUTHORIZED);
    request()
        .bearer_auth("management-fixture-token-for-local-tests")
        .send()
        .await?
        .error_for_status()?;
    let runtime = format!("{configuration}/runtime");
    for path in ["state", "instance", "controllers/main", "recordings"] {
        let url = format!("{runtime}/{path}");
        let probe = |token: &str| {
            client
                .get(&url)
                .bearer_auth(token)
                .header("x-rua-expected-control-groups", r#"["left"]"#)
        };
        assert_eq!(
            probe("operator-cli").send().await?.status(),
            StatusCode::UNAUTHORIZED
        );
        probe("management-fixture-token-for-local-tests")
            .send()
            .await?
            .error_for_status()?;
    }
    let robot = robot_url(&client, base, "operator-cli").await?;
    let state = format!("{robot}/state");
    assert_eq!(
        client.get(&state).send().await?.status(),
        StatusCode::UNAUTHORIZED
    );
    client
        .get(state)
        .bearer_auth("operator-cli")
        .send()
        .await?
        .error_for_status()?;
    let history = format!("{robot}/history/changes");
    assert!(
        client
            .get(history)
            .bearer_auth("operator-cli")
            .send()
            .await?
            .status()
            .is_success()
    );
    Ok(())
}

async fn robot_url(client: &Client, base: &str, token: &str) -> anyhow::Result<String> {
    let robots: Vec<hebbian_contracts::Robot> = client
        .get(format!("{base}/v1/robots"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let [robot] = robots.as_slice() else {
        anyhow::bail!("expected one robot, found {robots:?}");
    };
    Ok(format!("{base}/v1/robots/{}", robot.id))
}

fn workspace_client(peer: &'static str) -> reqwest::Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(reqwest::header::HeaderMap::from_iter([(
            reqwest::header::HeaderName::from_static("x-rua-client-ip"),
            reqwest::header::HeaderValue::from_static(peer),
        )]))
        .timeout(Duration::from_secs(5))
        .build()
}

async fn verify_revoked_control_token_cancels_job(
    client: &Client,
    base: &str,
) -> anyhow::Result<()> {
    let endpoint = format!("{base}/v1/account/api-tokens");
    let created: hebbian_contracts::CreatedAccountToken = client
        .post(&endpoint)
        .bearer_auth("teammate-cli")
        .json(&json!({"label": "job-monitor", "scope": "control"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let token = &created.token;
    let controller = robot_url(client, base, token).await?;
    let instance: hebbian_contracts::ServerInstance = client
        .get(format!("{controller}/instance"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let connected: hebbian_contracts::SessionConnection = client
        .post(format!("{controller}/session/connect"))
        .bearer_auth(token)
        .json(&json!({"client": "job-monitor", "record": false}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let connection = connected.connection_id.as_str();
    enable_test_controller(client, &controller, token, connection, &instance.id).await?;
    let job_id = submit_slow_job(client, &controller, token, connection, &instance.id).await?;
    exhaust_token_request_budget(&workspace_client("192.0.2.4")?, base).await?;
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let client = workspace_client("192.0.2.5")?;
    let running: hebbian_contracts::JobRun = client
        .get(format!("{controller}/job-runs/{job_id}"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(running.phase.is_active(), "{:?}", running.phase);
    assert_eq!(
        client
            .delete(format!("{endpoint}/{}", created.id))
            .bearer_auth("teammate-cli")
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    let finished: hebbian_contracts::JobRun = client
        .get(format!("{controller}/job-runs/{job_id}/completion"))
        .bearer_auth("teammate-cli")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(
        matches!(
            finished.phase,
            hebbian_contracts::JobRunPhase::Canceled { .. }
                | hebbian_contracts::JobRunPhase::Stopped {
                    failure: hebbian_contracts::ExecutionFailure::Cancellation { .. }
                }
        ),
        "{:?}",
        finished.phase
    );
    Ok(())
}

async fn enable_test_controller(
    client: &Client,
    controller: &str,
    token: &str,
    connection: &str,
    instance: &str,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let enabled = client
                .post(format!("{controller}/commands"))
                .bearer_auth(token)
                .header("x-rua-connection", connection)
                .json(&json!({
                    "operation_id": uuid::Uuid::new_v4().to_string(),
                    "server_instance_id": instance,
                    "control_group": "left",
                    "command": { "kind": "enable" },
                }))
                .send()
                .await?
                .error_for_status()?
                .json::<hebbian_contracts::CommandAnswer>()
                .await?;
            match enabled {
                hebbian_contracts::CommandAnswer::Accepted { .. } => return Ok(()),
                hebbian_contracts::CommandAnswer::Refused {
                    reason: hebbian_contracts::RejectionReason::NotEnabled,
                    ..
                } => {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                hebbian_contracts::CommandAnswer::Refused {
                    reason: hebbian_contracts::RejectionReason::ControlGroupBusy,
                    detail,
                } if detail.contains("superseded by a stop or controller interruption") => {
                    // WHY: Startup can interrupt the first enable before the simulator settles.
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                refusal @ hebbian_contracts::CommandAnswer::Refused { .. } => {
                    anyhow::bail!("Controller did not enable: {refusal:?}")
                }
            }
        }
    })
    .await?
}

async fn submit_slow_job(
    client: &Client,
    controller: &str,
    token: &str,
    connection: &str,
    instance: &str,
) -> anyhow::Result<String> {
    let steps: Vec<_> = (0..20).map(|step| json!({
        "control_groups": {"left": {"kind":"gripper", "gripper_opening": if step % 2 == 0 { 0.1 } else { 0.9 }, "max_joint_speed": 0.15}}
    })).collect();
    let input = json!({
        "request_id": uuid::Uuid::new_v4().to_string(),
        "server_instance_id": instance,
        "purpose": "Verify cancellation when control is revoked",
        "program": { "kind": "source", "job": { "steps": steps } },
    });
    let submit = || async {
        client
            .post(format!("{controller}/job-runs"))
            .bearer_auth(token)
            .header("x-rua-connection", connection)
            .json(&input)
            .send()
            .await?
            .error_for_status()
    };
    let response = submit().await?;
    let original_trace_id = response.headers()["x-rua-trace-id"].to_str()?.to_owned();
    let job_id: String = response.json().await?;
    let replayed = submit().await?;
    assert_ne!(replayed.headers()["x-rua-trace-id"], original_trace_id);
    assert_eq!(replayed.json::<String>().await?, job_id);

    let saved: hebbian_contracts::ExecutionTrace = client
        .get(format!("{controller}/job-runs/{job_id}/trace"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let saved_trace = saved
        .submission
        .trace_context
        .and_then(|context| context.trace)
        .ok_or_else(|| {
            anyhow::anyhow!("The first workspace request trace must be saved with the run")
        })?;
    assert_eq!(
        saved_trace.traceparent.split('-').nth(1),
        Some(original_trace_id.as_str())
    );
    Ok(job_id)
}

async fn open_several_controller_events(
    robot: &str,
    token: &str,
) -> anyhow::Result<reqwest::Response> {
    let client = workspace_client("192.0.2.8")?;
    let first = open_controller_events(&client, robot, token).await?;
    let mut other_streams = Vec::new();
    for _ in 0..7 {
        other_streams.push(open_controller_events(&client, robot, token).await?);
    }
    Ok(first)
}

async fn open_controller_events(
    client: &Client,
    robot: &str,
    token: &str,
) -> anyhow::Result<reqwest::Response> {
    let url = format!("{robot}/events");
    let mut stream = client
        .get(url)
        .timeout(Duration::from_secs(20))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?;
    let snapshot = stream
        .chunk()
        .await?
        .context("Controller did not send a snapshot")?;
    assert!(String::from_utf8_lossy(&snapshot).contains("event: snapshot"));
    Ok(stream)
}

async fn exhaust_token_request_budget(client: &Client, base: &str) -> anyhow::Result<()> {
    let control_groups = format!("{base}/v1/robots");
    let forged = format!("rua_account_{}", "0".repeat(64));
    for _ in 0..33 {
        assert_eq!(
            client
                .get(&control_groups)
                .bearer_auth(&forged)
                .send()
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    for attempt in 1..32 {
        assert_eq!(
            client
                .get(&control_groups)
                .bearer_auth(format!("rua_account_{attempt:064x}"))
                .send()
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        client
            .get(&control_groups)
            .bearer_auth(format!("rua_account_{}", "1".repeat(64)))
            .send()
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        client
            .get(control_groups)
            .header("x-rua-client-ip", "192.0.2.3")
            .bearer_auth(&forged)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
    );
    Ok(())
}

#[derive(Default)]
struct IntrospectionGate {
    waiting: tokio::sync::Notify,
    resume: tokio::sync::Mutex<()>,
}

async fn identity_provider(introspection: Arc<IntrospectionGate>) -> anyhow::Result<(String, u64)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let issuer = format!("http://{}", listener.local_addr()?);
    let introspection_issuer = issuer.clone();
    let expiration = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 600;
    let router = Router::new().route(
        "/introspect",
        routing::post(
            move |Form(form): Form<HashMap<String, String>>| async move {
                let operator = form["token"] == "operator-cli";
                let teammate = form["token"] == "teammate-cli";
                if teammate && introspection.resume.try_lock().is_err() {
                    introspection.waiting.notify_one();
                    drop(introspection.resume.lock().await);
                }
                Json(json!({
                    "active": operator || teammate, "iss": introspection_issuer, "aud": "rua-api",
                    "sub": if operator { "operator" } else { "teammate" },
                    "exp": expiration, "token_type": "Bearer",
                    "client_id": "rua-native"
                }))
            },
        ),
    );
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok((issuer, expiration))
}
