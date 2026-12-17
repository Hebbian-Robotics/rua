#![allow(
    clippy::unwrap_used,
    reason = "Fixtures and their expected response fields must exist"
)]

use anyhow::Context;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{Form, Json, Router, routing};
use reqwest::{Client, StatusCode};
use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, BufReader};

const API_ORIGIN: &str = "https://api.rua.example";

#[tokio::test]
async fn a_custom_catalog_requires_a_server_extension() -> anyhow::Result<()> {
    let instance = tempfile::tempdir()?;
    let config = instance.path().join("configuration");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let output = super::controller_process::server_command(&checkout, instance.path(), &config)
        .env("RUA_WORKSPACE_CATALOG", "external")
        .output()
        .await?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("This server launcher only supports the built-in workspace catalog")
    );
    Ok(())
}

#[tokio::test]
async fn account_tokens_enforce_scope_and_revoke_control() -> anyhow::Result<()> {
    exercise_workspace_auth(false).await
}

#[tokio::test]
async fn shared_routes_coexist_with_protected_controller_management() -> anyhow::Result<()> {
    exercise_workspace_auth(true).await
}

async fn exercise_workspace_auth(hosted_management: bool) -> anyhow::Result<()> {
    let (fixture, expiration) = identity_provider().await?;
    let instance = tempfile::tempdir()?;
    let config = instance.path().join("configuration");
    let provider_config = instance.path().join("oidc.json");
    super::controller_records::write(
        &config,
        &json!({"main": {"deployment": {"mode": "stand_in"},
            "arms": {"left": super::controller_records::simulated_arm(None)}}}),
    )?;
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
        super::controller_process::server_command(&checkout, instance.path(), &config);
    if hosted_management {
        command
            .env(
                "RUA_MANAGEMENT_TOKEN",
                "management-fixture-token-for-local-tests",
            )
            .env("RUA_REQUIRE_CONTROLLER_MEMBERSHIP", "true");
    }
    let mut server = command
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://127.0.0.1:1/v1/traces",
        )
        .env("OTEL_TRACES_SAMPLER", "always_on")
        .env("RUA_WORKSPACE_OIDC_CONFIG", &provider_config)
        .env("RUA_WORKSPACE_INTROSPECTION_SECRET", "introspection-secret")
        .env(
            "RUA_WORKSPACE_DATABASE",
            instance.path().join("workspaces.sqlite3"),
        )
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

    if hosted_management {
        verify_management_auth(&base).await?;
        server.kill().await?;
        return Ok(());
    }
    let client = workspace_client("192.0.2.55")?;
    let workspace_id = add_workspace_member(&client, &base).await?;
    verify_account_token_api(&client, &base, &workspace_id, &fixture, expiration).await?;
    verify_revoked_control_token_cancels_job(&client, &base).await?;
    server.kill().await?;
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
    let mut events = open_several_controller_events(&robot, &created.token).await?;
    set_workspace_member(client, base, workspace_id, "remove").await?;
    tokio::time::timeout(Duration::from_secs(8), async {
        while events.chunk().await?.is_some() {}
        anyhow::Ok(())
    })
    .await??;
    set_workspace_member(client, base, workspace_id, "admin").await?;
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

async fn verify_mcp_robot_tools(
    client: &Client,
    base: &str,
    robot: &str,
    read_token: &str,
) -> anyhow::Result<()> {
    let request = |method: &str, params: serde_json::Value| {
        client
            .post(format!("{base}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
    };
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
    assert_eq!(names, [Some("list_robots"), Some("observe_robot")]);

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
    assert_eq!(state["arms"][0]["arm"], "left");
    assert_eq!(state["surface_guard"]["leeway_mm"], 10.0);

    let other = "00000000-0000-4000-8000-000000000001";
    let refused = call("observe_robot", json!({"robot_id": other})).await?;
    assert_eq!(refused["isError"], true);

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
    let waiting = request(
        "tools/call",
        json!({"name": "observe_robot",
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

    let oversized = request("tools/list", json!({"padding": "x".repeat(100_000)}))
        .bearer_auth(read_token)
        .send()
        .await?;
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    Ok(())
}

async fn verify_management_auth(base: &str) -> anyhow::Result<()> {
    let client = workspace_client("192.0.2.5")?;
    let configuration = format!("{base}/v1/controllers/main/configuration");
    let request = || {
        client
            .get(&configuration)
            .header("x-rua-expected-controller-arms", r#"["left"]"#)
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
                .header("x-rua-expected-controller-arms", r#"["left"]"#)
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
                    "arm": "left",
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
                    reason: hebbian_contracts::RejectionReason::ArmBusy,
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
        "arms": {"left": {"kind":"gripper", "gripper_opening": if step % 2 == 0 { 0.1 } else { 0.9 }, "max_joint_speed": 0.15}}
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
    let arms = format!("{base}/v1/robots");
    let forged = format!("rua_account_{}", "0".repeat(64));
    let mut response_status = StatusCode::UNAUTHORIZED;
    for _ in 0..33 {
        response_status = client
            .get(&arms)
            .bearer_auth(&forged)
            .send()
            .await?
            .status();
        if response_status == StatusCode::TOO_MANY_REQUESTS {
            break;
        }
        assert_eq!(response_status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(response_status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        client
            .get(arms)
            .header("x-rua-client-ip", "192.0.2.3")
            .bearer_auth(&forged)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
    );
    Ok(())
}

async fn identity_provider() -> anyhow::Result<(String, u64)> {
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
