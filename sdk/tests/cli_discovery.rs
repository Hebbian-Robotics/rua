//! Verify API and robot selection in the CLI against a local HTTP server.

#![cfg(feature = "cli")]

use std::path::Path;
use std::process::{Command, Output};

use axum::extract::Path as RoutePath;
use axum::http::{HeaderMap, StatusCode};
use axum::{Json, Router, routing::get, routing::post};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;

const PICKER: &str = "d2000000-0000-4000-8000-000000000001";
const SORTER: &str = "d2000000-0000-4000-8000-000000000002";
const WORKSPACE: &str = "d1000000-0000-4000-8000-000000000001";

fn signed_in(headers: &HeaderMap) -> Result<(), StatusCode> {
    headers
        .get("authorization")
        .is_some_and(|header| header == "Bearer test-session")
        .then_some(())
        .ok_or(StatusCode::UNAUTHORIZED)
}

fn robot(id: &str, alias: Option<&str>, location: Option<&str>) -> Value {
    json!({
        "id": id, "workspace_id": WORKSPACE, "alias": alias, "location_name": location,
        "control_groups": [], "cameras": null, "readiness": "offline", "reservation": "unknown",
        "can_control": true
    })
}

/// An API with two robots: `picker` by alias and `rack-b` by location. Each
/// robot's capabilities say which robot answered.
async fn start_api() -> Result<(String, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    let robots = json!([
        robot(PICKER, Some("picker"), None),
        robot(SORTER, None, Some("rack-b"))
    ]);
    let listed = robots.clone();
    let app = Router::new()
        .route(
            "/version",
            get(|headers: HeaderMap| async move {
                signed_in(&headers)?;
                Ok::<_, StatusCode>(Json(json!({"version": "1.2.3", "commit": null})))
            }),
        )
        .route(
            "/v1/workspaces",
            get(|headers: HeaderMap| async move {
                signed_in(&headers)?;
                Ok::<_, StatusCode>(Json(json!({"workspaces": [
                    {"workspace": {"id": WORKSPACE, "name": "Lab"}, "role": "member"}
                ]})))
            }),
        )
        .route(
            "/v1/robots",
            get(move |headers: HeaderMap| async move {
                signed_in(&headers)?;
                Ok::<_, StatusCode>(Json(listed))
            }),
        )
        .route(
            "/v1/robots/{robot}",
            get(
                move |headers: HeaderMap, RoutePath(id): RoutePath<String>| async move {
                    signed_in(&headers)?;
                    robots
                        .as_array()
                        .and_then(|robots| robots.iter().find(|robot| robot["id"] == id.as_str()))
                        .cloned()
                        .map(Json)
                        .ok_or(StatusCode::NOT_FOUND)
                },
            ),
        )
        .route(
            "/v1/robots/{robot}/capabilities",
            get(
                |headers: HeaderMap, RoutePath(id): RoutePath<String>| async move {
                    signed_in(&headers)?;
                    Ok::<_, StatusCode>(Json(
                        json!({"recording_required":false,"remote_cameras": id == PICKER, "recording": id == SORTER}),
                    ))
                },
            ),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((origin, server))
}

/// Run the CLI with its own configuration directory and no inherited selection.
async fn rua(
    configuration: &Path,
    arguments: &[&str],
    environment: &[(&str, &str)],
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rua"));
    command
        .args(arguments)
        .env("XDG_CONFIG_HOME", configuration)
        .env_remove("RUA_API_URL")
        .env_remove("RUA_ROBOT")
        .env_remove("RUA_API_TOKEN")
        .envs(environment.iter().copied());
    Ok(tokio::task::spawn_blocking(move || command.output()).await??)
}

fn json_output(output: &Output) -> Result<Value, Box<dyn std::error::Error>> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// Which robot answered `rua capabilities`.
fn answered_by(capabilities: &Value) -> &'static str {
    if capabilities["remote_cameras"] == true {
        PICKER
    } else {
        SORTER
    }
}

#[tokio::test]
async fn doctor_and_version_report_the_api_and_the_selected_robot()
-> Result<(), Box<dyn std::error::Error>> {
    let (origin, server) = start_api().await?;
    let configuration = tempfile::tempdir()?;
    let doctor = |token: &'static str| {
        let origin = origin.clone();
        let configuration = configuration.path().to_owned();
        async move {
            rua(
                &configuration,
                &["doctor", "--api-url", &origin, "--robot", "picker"],
                &[("RUA_API_TOKEN", token)],
            )
            .await
        }
    };

    let report = json_output(&doctor("test-session").await?)?;
    assert_eq!(report["server"]["version"]["version"], "1.2.3");
    assert_eq!(
        report["robots"]["selected"],
        json!({"status": "ok", "id": PICKER})
    );
    assert_eq!(report["api_url"], format!("{origin}/"));

    let dressed = format!(
        "http://operator:opensesame@{}/?tracking=audit#fragment",
        origin.trim_start_matches("http://")
    );
    let redacted = rua(
        configuration.path(),
        &["doctor", "--api-url", &dressed, "--robot", "picker"],
        &[("RUA_API_TOKEN", "test-session")],
    )
    .await?;
    let redacted: Value = serde_json::from_slice(&redacted.stdout)?;
    assert_eq!(redacted["api_url"], format!("{origin}/"));
    let printed = serde_json::to_string(&redacted)?;
    for secret in ["opensesame", "operator", "tracking=audit", "fragment"] {
        assert!(
            !printed.contains(secret),
            "the report must not leak {secret:?}: {printed}"
        );
    }

    let rejected = doctor("rejected-session").await?;
    assert_eq!(rejected.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&rejected.stdout)?;
    assert_eq!(
        report["server"],
        json!({"status": "http_error", "http_status": 401})
    );
    assert_eq!(
        report["robots"],
        json!({"status": "rejected", "http_status": 401})
    );

    let version = rua(
        configuration.path(),
        &["version", "--server-only", "--json", "--api-url", &origin],
        &[("RUA_API_TOKEN", "test-session")],
    )
    .await?;
    assert_eq!(
        json_output(&version)?,
        json!({"version": "1.2.3", "commit": null, "binary_commit": null})
    );
    server.abort();
    Ok(())
}

// CONSTRAINT: Saved sign-ins are private files, which this test creates with Unix permissions.
#[cfg(unix)]
#[tokio::test]
async fn version_uses_the_saved_sign_in_for_the_api() -> Result<(), Box<dyn std::error::Error>> {
    let (origin, server) = start_api().await?;
    let configuration = tempfile::tempdir()?;
    let session_directory = configuration.path().join("rua");
    std::fs::create_dir(&session_directory)?;
    let expires_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + 3600;
    // CONSTRAINT: The CLI refuses a sign-in file other users can read.
    let session = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(session_directory.join("cloud-session.json"))?
    };
    serde_json::to_writer(
        session,
        &json!({
            "api_origin": origin,
            "auth_origin": origin,
            "client_id": "00000000-0000-0000-0000-000000000001",
            "access_token": "test-session",
            "refresh_token": "unused",
            "expires_at": expires_at,
        }),
    )?;
    let output = rua(
        configuration.path(),
        &["version", "--server-only", "--json", "--api-url", &origin],
        &[],
    )
    .await?;
    assert_eq!(json_output(&output)?["version"], "1.2.3");
    server.abort();
    Ok(())
}

#[tokio::test]
async fn a_robot_is_chosen_by_flag_then_environment_then_saved_choice()
-> Result<(), Box<dyn std::error::Error>> {
    let (origin, server) = start_api().await?;
    let configuration = tempfile::tempdir()?;
    let token = ("RUA_API_TOKEN", "test-session");
    let api = ("RUA_API_URL", origin.as_str());
    for (selection, expected) in [(PICKER, PICKER), ("picker", PICKER), ("rack-b", SORTER)] {
        let output = rua(
            configuration.path(),
            &["capabilities", "--robot", selection],
            &[token, api],
        )
        .await?;
        assert_eq!(answered_by(&json_output(&output)?), expected, "{selection}");
    }

    let ambiguous = rua(configuration.path(), &["capabilities"], &[token, api]).await?;
    assert_eq!(ambiguous.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("robot_selection"));

    let selected = rua(configuration.path(), &["select", "rack-b"], &[token, api]).await?;
    assert_eq!(json_output(&selected)?["robot"]["id"], SORTER);
    // INVARIANT: The saved choice belongs to its API; the URL is saved with it.
    let saved = rua(configuration.path(), &["capabilities"], &[token]).await?;
    assert_eq!(answered_by(&json_output(&saved)?), SORTER);
    let environment = rua(
        configuration.path(),
        &["capabilities"],
        &[token, ("RUA_ROBOT", "picker")],
    )
    .await?;
    assert_eq!(answered_by(&json_output(&environment)?), PICKER);
    let flag = rua(
        configuration.path(),
        &["capabilities", "--robot", PICKER],
        &[token, ("RUA_ROBOT", "rack-b")],
    )
    .await?;
    assert_eq!(answered_by(&json_output(&flag)?), PICKER);

    let cleared = rua(configuration.path(), &["select", "--clear"], &[token, api]).await?;
    assert_eq!(json_output(&cleared)?["robot"], Value::Null);
    let after_clear = rua(configuration.path(), &["capabilities"], &[token, api]).await?;
    assert_eq!(after_clear.status.code(), Some(2));
    server.abort();
    Ok(())
}

#[tokio::test]
async fn a_control_group_takes_one_expected_revision() -> Result<(), Box<dyn std::error::Error>> {
    let (origin, server) = start_api().await?;
    let configuration = tempfile::tempdir()?;
    let environment = [
        ("RUA_API_TOKEN", "test-session"),
        ("RUA_API_URL", origin.as_str()),
    ];
    let capabilities = async |second: &str| {
        rua(
            configuration.path(),
            &[
                "capabilities",
                "--robot",
                "picker",
                "--expected-revision",
                "arm=3",
                "--expected-revision",
                second,
            ],
            &environment,
        )
        .await
    };

    let duplicate = capabilities("arm=4").await?;
    assert_eq!(duplicate.status.code(), Some(2));
    let error = String::from_utf8_lossy(&duplicate.stderr);
    assert!(
        error.contains("duplicate --expected-revision for control group \"arm\""),
        "{error}"
    );

    let separate = capabilities("left=4").await?;
    assert_eq!(answered_by(&json_output(&separate)?), PICKER);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn the_local_version_does_not_need_the_robot() -> Result<(), Box<dyn std::error::Error>> {
    let configuration = tempfile::tempdir()?;
    let output = rua(
        configuration.path(),
        &["version", "--robot", "picker", "--json"],
        &[("RUA_API_URL", "https://unreachable.invalid")],
    )
    .await?;
    assert!(json_output(&output)?.is_object());
    Ok(())
}

#[tokio::test]
async fn options_before_the_command_are_refused() -> Result<(), Box<dyn std::error::Error>> {
    let configuration = tempfile::tempdir()?;
    let output = rua(configuration.path(), &["--robot", "picker", "state"], &[]).await?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("put the command before its options"));
    Ok(())
}

fn write_private_session_file(
    configuration: &Path,
    contents: &[u8],
) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    use std::io::Write as _;

    let session_directory = configuration.join("rua");
    std::fs::create_dir_all(&session_directory)?;
    let path = session_directory.join("cloud-session.json");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(contents)?;
    Ok(path)
}

#[tokio::test]
async fn auth_recovery_and_local_version_work_with_corrupt_or_expired_saved_state()
-> Result<(), Box<dyn std::error::Error>> {
    let discovery_requests = Arc::new(AtomicUsize::new(0));
    let refresh_requests = Arc::new(AtomicUsize::new(0));
    let discovery_count = Arc::clone(&discovery_requests);
    let refresh_count = Arc::clone(&refresh_requests);
    let app = Router::new()
        .route(
            "/rua-cloud.json",
            get(move || {
                let discovery_count = Arc::clone(&discovery_count);
                async move {
                    discovery_count.fetch_add(1, Ordering::AcqRel);
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        )
        .route(
            "/auth/v1/oauth/token",
            post(move || {
                let refresh_count = Arc::clone(&refresh_count);
                async move {
                    refresh_count.fetch_add(1, Ordering::AcqRel);
                    StatusCode::BAD_REQUEST
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let configuration = tempfile::tempdir()?;
    let expires_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + 3600;
    let valid_session = serde_json::to_vec(&json!({
        "api_origin": origin,
        "auth_origin": origin,
        "client_id": "00000000-0000-0000-0000-000000000001",
        "access_token": "valid-token",
        "refresh_token": "refresh-token",
        "expires_at": expires_at,
    }))?;
    let session_path = write_private_session_file(configuration.path(), &valid_session)?;
    let control_logout = rua(configuration.path(), &["auth", "logout"], &[]).await?;
    assert_eq!(json_output(&control_logout)?, json!({"signed_in": false}));
    assert!(!session_path.exists());

    write_private_session_file(configuration.path(), b"{invalid-json")?;
    std::fs::write(
        configuration.path().join("rua/robot.json"),
        b"{invalid-json",
    )?;

    let local_version = rua(configuration.path(), &["version", "--json"], &[]).await?;
    assert!(json_output(&local_version)?.get("version").is_some());

    let server_version = rua(
        configuration.path(),
        &["version", "--server-only", "--json"],
        &[],
    )
    .await?;
    assert_eq!(server_version.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&server_version.stderr).contains("robot.json"));

    let login_with_corrupt = rua(
        configuration.path(),
        &["auth", "login", "--cloud-url", &origin],
        &[],
    )
    .await?;
    assert!(!login_with_corrupt.status.success());
    assert_eq!(discovery_requests.load(Ordering::Acquire), 1);
    assert!(String::from_utf8_lossy(&login_with_corrupt.stderr).contains("rua-cloud.json"));

    let logout_corrupt = rua(configuration.path(), &["auth", "logout"], &[]).await?;
    assert_eq!(json_output(&logout_corrupt)?, json!({"signed_in": false}));
    assert!(!session_path.exists());

    std::fs::remove_file(configuration.path().join("rua/robot.json"))?;
    let expired_session = serde_json::to_vec(&json!({
        "api_origin": origin,
        "auth_origin": origin,
        "client_id": "00000000-0000-0000-0000-000000000001",
        "access_token": "expired-token",
        "refresh_token": "revoked-refresh-token",
        "expires_at": 1,
    }))?;
    write_private_session_file(configuration.path(), &expired_session)?;

    let login_with_expired = rua(
        configuration.path(),
        &["auth", "login", "--cloud-url", &origin],
        &[],
    )
    .await?;
    assert!(!login_with_expired.status.success());
    assert_eq!(discovery_requests.load(Ordering::Acquire), 2);
    assert_eq!(refresh_requests.load(Ordering::Acquire), 0);

    let logout_expired = rua(configuration.path(), &["auth", "logout"], &[]).await?;
    assert_eq!(json_output(&logout_expired)?, json!({"signed_in": false}));
    assert!(!session_path.exists());
    assert_eq!(refresh_requests.load(Ordering::Acquire), 0);

    server.abort();
    Ok(())
}
