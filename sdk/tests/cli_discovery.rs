//! Verify the read-only CLI discovery commands against a local HTTP server.

#![cfg(feature = "cli")]

use std::process::{Command, Output};

use axum::http::{HeaderMap, StatusCode};
use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[tokio::test]
async fn cli_reports_server_metadata_and_hosted_access() -> Result<(), Box<dyn std::error::Error>> {
    let app = Router::new()
        .route(
            "/version",
            get(|| async { Json(json!({"version": "1.2.3", "commit": null})) }),
        )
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
                .env("HEBBIAN_RUA_BEARER_TOKEN", token)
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
    assert_eq!(report["server"]["status"], "ok");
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
                .env_remove("HEBBIAN_RUA_BEARER_TOKEN")
                .output()
        })
        .await??;
        assert!(output.status.success());
        assert_eq!(serde_json::from_slice::<Value>(&output.stdout)?, expected);
    }

    server.abort();
    Ok(())
}
