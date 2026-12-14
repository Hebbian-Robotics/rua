//! Verify the read-only CLI discovery commands against a local HTTP server.

#![cfg(feature = "cli")]

use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, StatusCode};
use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use tokio::net::TcpListener;

async fn protected_version(headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    if headers
        .get("authorization")
        .is_some_and(|header| header == "Bearer test-session")
    {
        Ok(Json(json!({"version": "1.2.3", "commit": null})))
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

#[tokio::test]
async fn cli_reports_server_metadata_and_hosted_access() -> Result<(), Box<dyn std::error::Error>> {
    let app = Router::new()
        .route("/version", get(protected_version))
        .route(
            "/capabilities",
            get(|| async { Json(json!({"remote_cameras": true, "recording": false})) }),
        )
        .route(
            "/v1/arm-assignments",
            get(|headers: HeaderMap| async move {
                if headers
                    .get("authorization")
                    .is_some_and(|header| header == "Bearer test-session")
                {
                    Ok(Json(json!({"arms": []})))
                } else {
                    Err(StatusCode::UNAUTHORIZED)
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let run_doctor = |token: &'static str| {
        let origin = origin.clone();
        tokio::task::spawn_blocking(move || {
            Command::new(env!("CARGO_BIN_EXE_rua"))
                .args(["doctor", "--server", &origin, "--api-url", &origin])
                .env("RUA_API_TOKEN", token)
                .output()
        })
    };

    let Output { status, stdout, .. } = run_doctor("test-session").await??;
    assert!(status.success());
    let report: Value = serde_json::from_slice(&stdout)?;
    assert_eq!(report["server"]["status"], "ok");
    assert_eq!(report["server"]["version"]["version"], "1.2.3");
    assert_eq!(report["account"]["status"], "authenticated");
    assert_eq!(report["arms"], json!({"status": "ok", "assigned": []}));

    let Output { status, stdout, .. } = run_doctor("rejected-session").await??;
    assert_eq!(status.code(), Some(1));
    let report: Value = serde_json::from_slice(&stdout)?;
    assert_eq!(
        report["server"],
        json!({"status": "http_error", "http_status": 401})
    );
    assert_eq!(
        report["account"],
        json!({"status": "rejected", "http_status": 401})
    );
    assert_eq!(report["arms"]["status"], "skipped");

    for (arguments, expected) in [
        (
            vec!["version", "--server-only", "--json"],
            json!({"version": "1.2.3", "commit": null, "binary_commit": null}),
        ),
        (
            vec!["capabilities"],
            json!({"remote_cameras": true, "recording": false}),
        ),
    ] {
        let origin = origin.clone();
        let output = tokio::task::spawn_blocking(move || {
            Command::new(env!("CARGO_BIN_EXE_rua"))
                .args(arguments)
                .args(["--server", &origin])
                .env("RUA_API_TOKEN", "test-session")
                .output()
        })
        .await??;
        assert!(output.status.success());
        assert_eq!(serde_json::from_slice::<Value>(&output.stdout)?, expected);
    }

    server.abort();
    Ok(())
}

#[tokio::test]
async fn version_uses_saved_sign_in_for_a_scoped_server() -> Result<(), Box<dyn std::error::Error>>
{
    let app = Router::new().route("/v1/controllers/main/version", get(protected_version));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let config = tempfile::tempdir()?;
    let session_directory = config.path().join("rua");
    std::fs::create_dir(&session_directory)?;
    let expires_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 3600;
    let session = tempfile::NamedTempFile::new_in(&session_directory)?;
    serde_json::to_writer(
        session.as_file(),
        &json!({
            "api_origin": origin,
            "auth_origin": origin,
            "client_id": "00000000-0000-0000-0000-000000000001",
            "access_token": "test-session",
            "refresh_token": "unused",
            "expires_at": expires_at,
        }),
    )?;
    session.persist(session_directory.join("cloud-session.json"))?;
    let controller_url = format!("{origin}/v1/controllers/main");
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_rua"))
            .args([
                "version",
                "--server-only",
                "--json",
                "--server",
                &controller_url,
            ])
            .env_remove("RUA_API_TOKEN")
            .env("XDG_CONFIG_HOME", config.path())
            .output()
    })
    .await??;
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?["version"],
        "1.2.3"
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn robot_selection_routes_to_the_controller() -> Result<(), Box<dyn std::error::Error>> {
    let workspace = "d1000000-0000-4000-8000-000000000001";
    let robot = "d2000000-0000-4000-8000-000000000001";
    let location = "d2000000-0000-4000-8000-000000000099";
    let app = Router::new()
        .route(
            "/v1/workspaces",
            get(move |headers: HeaderMap| async move {
                if headers.get("authorization").is_some_and(|value| value == "Bearer test-session") {
                    Ok(Json(json!({"workspaces":[{"workspace":{"id":workspace,"name":"Lab"},"role":"member"}]})))
                } else {
                    Err(StatusCode::UNAUTHORIZED)
                }
            }),
        )
        .route(
            "/v1/workspaces/{workspace}/robots",
            get(move |headers: HeaderMap| async move {
                if headers
                    .get("authorization")
                    .is_some_and(|value| value == "Bearer test-session")
                {
                    Ok(Json(
                        json!([{"id": robot, "controller_id": "main", "shared_runtime": false, "alias": location, "location_name": "picker", "workspace_id":workspace, "arms":[], "readiness":"offline", "reservation":"unknown","can_control":true}]),
                    ))
                } else {
                    Err(StatusCode::UNAUTHORIZED)
                }
            }),
        )
        .route(
            "/v1/controllers/main/capabilities",
            get(|headers: HeaderMap| async move {
                if headers
                    .get("authorization")
                    .is_some_and(|value| value == "Bearer test-session")
                {
                    Ok(Json(json!({"remote_cameras": true, "recording": false})))
                } else {
                    Err(StatusCode::UNAUTHORIZED)
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let list_origin = origin.clone();
    let listing = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_rua"))
            .args(["workspaces", "list", "--api-url", &list_origin])
            .env("RUA_API_TOKEN", "test-session")
            .output()
    })
    .await??;
    assert!(
        listing.status.success(),
        "{}",
        String::from_utf8_lossy(&listing.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&listing.stdout)?["workspaces"][0]["workspace"]["name"],
        "Lab"
    );
    for arguments in [
        vec!["capabilities", "--robot", robot],
        vec!["capabilities", "--robot", location],
        vec!["capabilities", "--robot", "picker"],
        vec!["capabilities", "--workspace", "lab", "--robot", "picker"],
    ] {
        let origin = origin.clone();
        let result = tokio::task::spawn_blocking(move || {
            Command::new(env!("CARGO_BIN_EXE_rua"))
                .args(arguments)
                .env("HEBBIAN_RUA_SERVER_URL", "http://127.0.0.1:1")
                .env("RUA_API_URL", origin)
                .env("RUA_API_TOKEN", "test-session")
                .output()
        })
        .await??;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&result.stdout)?["remote_cameras"],
            true
        );
    }
    server.abort();
    Ok(())
}

#[test]
fn local_version_does_not_resolve_selected_robot() -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_rua"))
        .args([
            "version",
            "--workspace",
            "d1000000-0000-4000-8000-000000000001",
            "--robot",
            "picker",
            "--json",
        ])
        .env_remove("RUA_API_TOKEN")
        .env("RUA_API_URL", "https://unreachable.invalid")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(serde_json::from_slice::<Value>(&output.stdout)?.is_object());
    Ok(())
}

#[test]
fn robot_selection_rejects_flags_before_the_command_and_direct_server_overrides()
-> Result<(), Box<dyn std::error::Error>> {
    for (arguments, expected_error) in [
        (
            vec!["--robot", "picker", "state"],
            "put the command before its options",
        ),
        (
            vec![
                "state",
                "--robot",
                "picker",
                "--server",
                "https://prod.example",
            ],
            "cannot be used with",
        ),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_rua"))
            .args(arguments)
            .output()?;
        assert_eq!(result.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&result.stderr).contains(expected_error));
    }
    Ok(())
}
