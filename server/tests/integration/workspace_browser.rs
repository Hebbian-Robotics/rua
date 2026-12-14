#![allow(
    clippy::unwrap_used,
    reason = "Fixtures and their expected response fields must exist"
)]

use anyhow::Context;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{Form, Json, Router, routing};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Response, StatusCode, Url};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, BufReader};

const PUBLIC_ORIGIN: &str = "https://rua.example";
const API_ORIGIN: &str = "https://api.rua.example";

#[tokio::test]
async fn browser_sign_in_enforces_workspace_membership_and_sign_out() -> anyhow::Result<()> {
    exercise_browser_sign_in(false).await
}

#[tokio::test]
async fn shared_routes_coexist_with_protected_controller_management() -> anyhow::Result<()> {
    exercise_browser_sign_in(true).await
}

async fn exercise_browser_sign_in(hosted_management: bool) -> anyhow::Result<()> {
    let fixture = identity_provider().await?;
    let instance = tempfile::tempdir()?;
    let config = instance.path().join("server.json");
    let provider_config = instance.path().join("oidc.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&json!({
            "arms": {"left": {"profile": "so101-sim-only-no-real-arm", "profile_arm": "arm"}},
            "controllers": {"main": {"arms": ["left"], "deployment": {"mode": "stand_in"}}}
        }))?,
    )?;
    std::fs::write(
        &provider_config,
        serde_json::to_vec(&json!({
            "api_url": API_ORIGIN,
            "browser_url": PUBLIC_ORIGIN,
            "issuer": fixture,
            "audience": "rua-api",
            "cli_client_id": "rua-native",
            "browser_client_id": "rua-browser",
            "introspection_url": format!("{fixture}/introspect"),
            "introspection_client_id": "rua-server",
            "client_ip_header": "x-rua-client-ip",
            "operator_subject": "operator"
        }))?,
    )?;
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut command =
        super::controller_process::server_command(&checkout, instance.path(), &config);
    if hosted_management {
        command
            .arg("--configuration-directory")
            .arg(instance.path().join("configurations"))
            .env(
                "RUA_MANAGEMENT_TOKEN",
                "management-fixture-token-for-local-tests",
            )
            .env("RUA_REQUIRE_CONTROLLER_MEMBERSHIP", "true");
    }
    let mut server = command
        .env("RUA_WORKSPACE_OIDC_CONFIG", &provider_config)
        .env("RUA_WORKSPACE_INTROSPECTION_SECRET", "introspection-secret")
        .env("RUA_WORKSPACE_BROWSER_SECRET", "browser-secret")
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

    let client = workspace_client("192.0.2.1")?;
    if hosted_management {
        verify_management_auth(&base).await?;
        server.kill().await?;
        return Ok(());
    }
    let page = format!("{base}/workspaces");
    let anonymous = client.get(&page).send().await?;
    assert_eq!(anonymous.headers()["location"], "/workspaces/sign-in");
    let start = format!("{base}/workspaces/sign-in");
    assert_eq!(
        client.get(&start).send().await?.headers()["referrer-policy"],
        "strict-origin-when-cross-origin"
    );
    assert_eq!(
        client.post(&start).send().await?.status(),
        StatusCode::FORBIDDEN
    );
    let session = login(&client, &base, &fixture).await?;
    verify_account_token_api(&workspace_client("192.0.2.55")?, &base).await?;
    verify_signed_in(&client, &page, &session).await?;
    server.kill().await?;
    Ok(())
}

async fn verify_account_token_api(client: &Client, base: &str) -> anyhow::Result<()> {
    let endpoint = format!("{base}/v1/account/api-tokens");
    let input = json!({"label": "SDK automation", "scope": "read"});
    let created = client
        .post(&endpoint)
        .bearer_auth("operator-cli")
        .json(&input)
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(created.headers()["cache-control"], "no-store");
    let created: hebbian_contracts::CreatedAccountToken = created.json().await?;
    let listing = client
        .get(&endpoint)
        .bearer_auth("operator-cli")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(!listing.contains(&created.token));
    let listing: hebbian_contracts::AccountTokens = serde_json::from_str(&listing)?;
    assert_eq!(listing.tokens[0].id, created.id);
    assert_eq!(listing.tokens[0].label, "SDK automation");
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
        .bearer_auth("operator-cli")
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
    let state = format!("{base}/v1/controllers/main/state");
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
    let history = format!("{base}/v1/controllers/main/history/changes");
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

async fn login(client: &Client, base: &str, issuer: &str) -> anyhow::Result<String> {
    let start = format!("{base}/workspaces/sign-in");
    assert_eq!(
        client.get(&start).send().await?.headers()["referrer-policy"],
        "strict-origin-when-cross-origin"
    );
    let redirect = client
        .post(start)
        .header("Origin", PUBLIC_ORIGIN)
        .send()
        .await?;
    assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
    let pending = cookie(&redirect, "__Host-rua-sign-in");
    let authorization = Url::parse(redirect.headers()["location"].to_str()?)?;
    assert_eq!(authorization.path(), "/authorize");
    let query: HashMap<_, _> = authorization.query_pairs().into_owned().collect();
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(
        query["redirect_uri"],
        "https://rua.example/workspaces/callback"
    );
    let callback = format!("{base}/workspaces/callback");
    let complete = |callback_cookie: &str, issuer: &str| {
        client
            .get(&callback)
            .header("Cookie", callback_cookie)
            .query(&[
                ("state", query["state"].as_str()),
                ("code", query["code_challenge"].as_str()),
                ("iss", issuer),
            ])
    };
    assert_eq!(
        complete("", issuer).send().await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        complete(&pending, "https://other.example")
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let response = complete(&pending, issuer).send().await?;
    assert_eq!(response.headers()["location"], "/workspaces");
    assert_eq!(
        complete(&pending, issuer).send().await?.status(),
        StatusCode::BAD_REQUEST
    );
    Ok(cookie(&response, "__Host-rua-session"))
}

async fn verify_signed_in(client: &Client, page: &str, session: &str) -> anyhow::Result<()> {
    let dashboard = client
        .get(page)
        .header("Cookie", session)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(dashboard.contains("No workspaces are assigned to your account."));
    assert!(!dashboard.contains("Create workspace"));
    let workspaces_url = page.replace("/workspaces", "/v1/workspaces");
    let catalog: serde_json::Value = client
        .get(&workspaces_url)
        .bearer_auth("operator-cli")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let default_workspace = catalog["workspaces"][0]["workspace"]["id"]
        .as_str()
        .unwrap();
    client
        .post(format!("{workspaces_url}/{default_workspace}/members"))
        .bearer_auth("operator-cli")
        .json(&json!({"subject":"teammate","role":"admin"}))
        .send()
        .await?
        .error_for_status()?;
    let updated = client
        .get(page)
        .header("Cookie", session)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(updated.contains("Controller main"));
    for label in [
        "Manage members",
        "Create workspace",
        "Move arm",
        "Assign arm",
    ] {
        assert!(!updated.contains(label));
    }
    assert!(updated.contains("API tokens"));
    let token = create_account_token(client, page, session, &workspaces_url).await?;
    verify_revoked_control_token_cancels_job(&workspace_client("192.0.2.4")?, page, session)
        .await?;
    let mut events = open_controller_events_with_budget(page, &token).await?;
    let mutation = client
        .post(page)
        .header("Cookie", session)
        .header("Origin", PUBLIC_ORIGIN)
        .form(&[("name", "Unexpected")])
        .send()
        .await?;
    assert_eq!(mutation.status(), StatusCode::METHOD_NOT_ALLOWED);
    client
        .post(format!("{workspaces_url}/{default_workspace}/members"))
        .bearer_auth("operator-cli")
        .json(&json!({"subject":"teammate","role":"remove"}))
        .send()
        .await?
        .error_for_status()?;
    let after_removal = client
        .get(page)
        .header("Cookie", session)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(after_removal.contains("No workspaces are assigned to your account."));
    tokio::time::timeout(Duration::from_secs(8), async {
        while events.chunk().await?.is_some() {}
        anyhow::Ok(())
    })
    .await??;
    verify_account_token_removal(client, page, session, &token).await?;
    verify_sign_out(client, page, session).await?;
    verify_token_request_budget(client, page).await
}

async fn verify_revoked_control_token_cancels_job(
    client: &Client,
    page: &str,
    session: &str,
) -> anyhow::Result<()> {
    let token_page = format!("{page}/api-tokens");
    let issued = client
        .post(&token_page)
        .header("Cookie", session)
        .header("Origin", PUBLIC_ORIGIN)
        .form(&[("label", "job-monitor"), ("scope", "control")])
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let token = issued
        .split_once(r#"id="new-token" readonly value=""#)
        .and_then(|(_, rest)| rest.split('"').next())
        .context("Control token was not displayed")?;
    let token_id = issued
        .split("<li>")
        .find(|row| row.contains("job-monitor ·"))
        .and_then(|row| row.split_once(r#"name="id" value=""#))
        .and_then(|(_, rest)| rest.split('"').next())
        .context("Control token revoke form was not displayed")?;
    let controller = page.replace("/workspaces", "/v1/controllers/main");
    let instance: hebbian_contracts::ServerInstance = client
        .get(format!("{controller}/instance"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    enable_test_controller(client, &controller, token, &instance.id).await?;
    let job_id = submit_slow_job(client, &controller, token, &instance.id).await?;
    exhaust_token_request_budget(client, page, "192.0.2.4").await?;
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
            .post(format!("{token_page}/revoke"))
            .header("Cookie", session)
            .header("Origin", PUBLIC_ORIGIN)
            .form(&[("id", token_id)])
            .send()
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let finished: hebbian_contracts::JobRun = client
        .get(format!("{controller}/job-runs/{job_id}/completion"))
        .bearer_auth("operator-cli")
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
    instance: &str,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let enabled = client
                .post(format!("{controller}/commands"))
                .bearer_auth(token)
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
    instance: &str,
) -> anyhow::Result<String> {
    let steps: Vec<_> = (0..20).map(|step| json!({
        "arms": {"left": {"kind":"gripper", "gripper_opening": if step % 2 == 0 { 0.1 } else { 0.9 }, "max_joint_speed": 0.15}}
    })).collect();
    Ok(client
        .post(format!("{controller}/job-runs"))
        .bearer_auth(token)
        .json(&json!({
            "request_id": uuid::Uuid::new_v4().to_string(),
            "server_instance_id": instance,
            "purpose": "Verify cancellation when control is revoked",
            "program": {"kind": "source", "job": {"steps": steps}},
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn open_controller_events_with_budget(
    page: &str,
    token: &str,
) -> anyhow::Result<reqwest::Response> {
    let client = workspace_client("192.0.2.8")?;
    let first = open_controller_events(&client, page, token).await?;
    let mut other_streams = Vec::new();
    for _ in 0..3 {
        other_streams.push(open_controller_events(&client, page, token).await?);
    }
    let other_peer = workspace_client("192.0.2.9")?;
    let url = page.replace("/workspaces", "/v1/controllers/main/events");
    assert_eq!(
        other_peer
            .get(url)
            .bearer_auth(token)
            .send()
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(other_streams);
    Ok(first)
}

async fn open_controller_events(
    client: &Client,
    page: &str,
    token: &str,
) -> anyhow::Result<reqwest::Response> {
    let url = page.replace("/workspaces", "/v1/controllers/main/events");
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

async fn create_account_token(
    client: &Client,
    page: &str,
    session: &str,
    workspaces_url: &str,
) -> anyhow::Result<String> {
    let token_page = format!("{page}/api-tokens");
    let invalid = client
        .post(&token_page)
        .header("Cookie", session)
        .header("Origin", PUBLIC_ORIGIN)
        .form(&[("label", "   "), ("scope", "read")])
        .send()
        .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert!(
        invalid.headers()["content-type"]
            .to_str()?
            .starts_with("text/html")
    );
    let invalid_page = invalid.text().await?;
    assert!(invalid_page.contains("Enter a token name of 1 to 80 characters"));
    assert!(invalid_page.contains("Create API token"));
    let issued = client
        .post(&token_page)
        .header("Cookie", session)
        .header("Origin", PUBLIC_ORIGIN)
        .form(&[("label", "<automation>"), ("scope", "read")])
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let token = issued
        .split_once(r#"id="new-token" readonly value=""#)
        .and_then(|(_, rest)| rest.split('"').next())
        .context("Token creation did not show a secret")?
        .to_owned();
    assert!(token.starts_with("rua_account_"));
    assert!(issued.contains("&lt;automation&gt;"));
    let listing = client
        .get(token_page)
        .header("Cookie", session)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(!listing.contains(&token));
    assert_eq!(
        client
            .post(page.replace("/workspaces", "/v1/controllers/main/commands"))
            .bearer_auth(&token)
            .json(&json!({}))
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN,
    );
    let arms_url = page.replace("/workspaces", "/v1/arms");
    let arms: serde_json::Value = client
        .get(arms_url)
        .bearer_auth(&token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(arms, json!([{"id":"left","controller_id":"main"}]));
    let assignments: serde_json::Value = client
        .get(page.replace("/workspaces", "/v1/arm-assignments"))
        .bearer_auth(&token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(assignments["arms"][0]["id"], "left");
    assert_eq!(
        client
            .post(workspaces_url)
            .bearer_auth(&token)
            .json(&json!({"name":"Forbidden"}))
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    Ok(token)
}

async fn verify_account_token_removal(
    client: &Client,
    page: &str,
    session: &str,
    token: &str,
) -> anyhow::Result<()> {
    let arms_url = page.replace("/workspaces", "/v1/arms");
    let arms: serde_json::Value = client
        .get(&arms_url)
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(arms, json!([]));
    let token_page = format!("{page}/api-tokens");
    let listing = client
        .get(&token_page)
        .header("Cookie", session)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let id = listing
        .split_once(r#"name="id" value=""#)
        .and_then(|(_, rest)| rest.split('"').next())
        .context("Token listing did not show a revoke form")?;
    assert_eq!(
        client
            .post(format!("{token_page}/revoke"))
            .header("Cookie", session)
            .header("Origin", PUBLIC_ORIGIN)
            .form(&[("id", id)])
            .send()
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        client
            .get(arms_url)
            .bearer_auth(token)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    Ok(())
}

async fn verify_token_request_budget(client: &Client, page: &str) -> anyhow::Result<()> {
    exhaust_token_request_budget(client, page, "192.0.2.2").await
}

async fn exhaust_token_request_budget(
    client: &Client,
    page: &str,
    peer: &'static str,
) -> anyhow::Result<()> {
    let arms = page.replace("/workspaces", "/v1/arms");
    let forged = format!("rua_account_{}", "0".repeat(64));
    let mut response_status = StatusCode::UNAUTHORIZED;
    for _ in 0..33 {
        response_status = client
            .get(&arms)
            .header("x-rua-client-ip", peer)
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

async fn verify_sign_out(client: &Client, page: &str, session: &str) -> anyhow::Result<()> {
    let cross_site = client
        .post(format!("{page}/sign-out"))
        .header("Cookie", session)
        .header("Origin", "https://other.example")
        .send()
        .await?;
    assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
    let logout = client
        .post(format!("{page}/sign-out"))
        .header("Cookie", session)
        .header("Origin", PUBLIC_ORIGIN)
        .send()
        .await?;
    assert_eq!(logout.headers()["location"], "/workspaces/sign-in");
    assert_eq!(
        client
            .get(page)
            .header("Cookie", session)
            .send()
            .await?
            .headers()["location"],
        "/workspaces/sign-in"
    );
    Ok(())
}

fn cookie(response: &Response, name: &str) -> String {
    let header = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|header| header.to_str().unwrap())
        .find(|header| header.starts_with(&format!("{name}=")))
        .unwrap();
    for attribute in ["Path=/", "Secure", "HttpOnly", "SameSite=Lax"] {
        assert!(header.split("; ").any(|part| part == attribute));
    }
    header.split(';').next().unwrap().to_owned()
}

async fn identity_provider() -> anyhow::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let issuer = format!("http://{}", listener.local_addr()?);
    let metadata = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["client_secret_post"],
        "authorization_response_iss_parameter_supported": true
    });
    let introspection_issuer = issuer.clone();
    let expiration = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 600;
    let router = Router::new()
        .route("/.well-known/openid-configuration", routing::get(move || async move { Json(metadata) }))
        .route("/token", routing::post(|Form(form): Form<HashMap<String, String>>| async move {
            assert_eq!(form["client_id"], "rua-browser");
            assert_eq!(form["client_secret"], "browser-secret");
            assert_eq!(form["grant_type"], "authorization_code");
            assert_eq!(form["code"], URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())));
            Json(json!({"access_token":"browser-test-token", "expires_in":600, "token_type":"Bearer"}))
        }))
        .route("/introspect", routing::post(move |Form(form): Form<HashMap<String, String>>| async move {
            let browser = form["token"] == "browser-test-token";
            let operator = form["token"] == "operator-cli";
            Json(json!({
                "active": browser || operator, "iss": introspection_issuer, "aud": "rua-api",
                "sub": if browser { "teammate" } else { "operator" },
                "exp": expiration, "token_type": "Bearer",
                "client_id": if browser { "rua-browser" } else { "rua-native" }
            }))
        }));
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok(issuer)
}
