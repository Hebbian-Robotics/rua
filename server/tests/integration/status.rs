use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hebbian_rua_controller::config::ControllerConfig;
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_controller::plant::NoPhysicsStandIn;
use hebbian_rua_core::runtime::JobRuntime;
use hebbian_rua_core::server_api::{HttpListener, HttpScope};
use hebbian_rua_server::media_status::MediaStatus;
use hebbian_rua_server::run_telemetry::LiveRunStore;
use hebbian_rua_server::web::{self, MediaCapabilities, WebSettings};
use server_access::Credentials;

const ROBOT_ID: &str = "9b0c7c8e-6f1a-4c55-9d2e-3f6b1a2c4d5e";

#[test]
fn status_requires_published_video_only_when_requested() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let companion = directory.path().join("media-probe");
    std::fs::write(
        &companion,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \"$TEST_VIDEO_PUBLISHED\"\n",
    )?;
    std::fs::set_permissions(&companion, std::fs::Permissions::from_mode(0o755))?;
    let credentials = Credentials::from_values([
        Some("ws://127.0.0.1".into()),
        Some("test-key".into()),
        Some("test-secret".into()),
    ])?;
    for (capabilities, video_published, message) in [
        (
            MediaCapabilities::LocalOnly,
            false,
            "off. Local cameras only",
        ),
        (
            MediaCapabilities::LiveKit {
                credentials: credentials.clone(),
                recording: None,
            },
            false,
            "connected, waiting for cameras",
        ),
        (
            MediaCapabilities::LiveKit {
                credentials,
                recording: None,
            },
            true,
            "connected, video published",
        ),
    ] {
        check_status(&companion, capabilities, video_published, message)?;
    }
    Ok(())
}

fn check_status(
    companion: &Path,
    capabilities: MediaCapabilities,
    video_published: bool,
    message: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let (listener, job_runtime) = HttpListener::start("127.0.0.1:0", |runtime, address| {
        let job_runtime = JobRuntime::new(runtime, Arc::default());
        let scope = HttpScope::new(
            Arc::clone(&job_runtime),
            Vec::new(),
            Arc::new(LiveRunStore::default()),
        );
        let (web_routes, _) = web::mount(
            runtime,
            address,
            WebSettings {
                local_cameras_only: !capabilities.remote_cameras(),
                camera_publish_issuer: hebbian_rua_server::web::CameraPublishIssuer::AllowLocal,
                recordings_directory: std::env::temp_dir(),
                recording_archive: None,
                enable_recording: false,
                media_address: None,
                disable_camera_forwarding: true,
                media_executable: companion.into(),
                room: None,
                shared_cameras: std::collections::BTreeMap::new(),
                camera_page_url: web::DEFAULT_CAMERA_PAGE_URL.into(),
                media_status: MediaStatus::default(),
            },
            capabilities,
            || true,
        );
        // CONSTRAINT: A server serves each robot under /v1/robots/{id} beside the
        // list that status reads to find it.
        let listing = serde_json::json!([{
            "id": ROBOT_ID,
            "workspace_id": "ws-1",
            "alias": null,
            "location_name": null,
            "control_groups": [],
            "cameras": null,
            "readiness": "ready",
            "reservation": "available",
            "can_control": true,
        }]);
        Ok((
            axum::Router::new()
                .route(
                    "/v1/robots",
                    axum::routing::get(move || async move { axum::Json(listing) }),
                )
                .nest(
                    &format!("/v1/robots/{ROBOT_ID}"),
                    scope.routes().merge(web_routes),
                ),
            job_runtime,
        ))
    })?;
    let config = ControllerConfig::parse(include_str!(
        "../../../server-core/tests/support/two_joint_config.json"
    ))?;
    let authority = Arc::new(MotionAuthority::new());
    let (link, endpoint) = Link::new(&config, Arc::clone(&authority))?;
    job_runtime.attach_control_groups(BTreeMap::from([("arm".into(), link.handle())]), authority);
    let shutdown = Arc::new(AtomicBool::new(false));
    let controller_shutdown = shutdown.clone();
    let controller = std::thread::spawn(move || {
        hebbian_rua_controller::control_loop::run(
            &mut NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02),
            &mut Some(endpoint),
            &config,
            Some(Duration::from_secs(5)),
            &controller_shutdown,
        );
    });

    link.handle()
        .wait_for_recent_report(Duration::from_secs(5))
        .ok_or("Simulator did not publish initial control group feedback")?;

    let server_address = format!("http://{}", listener.local_address());
    for require_video in [false, true] {
        let mut status = std::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"));
        status
            .args(["status", "--api-url", &server_address])
            .env_remove("RUA_ROBOT")
            .env_remove("RUA_API_TOKEN")
            .env("HEBBIAN_MEDIA", companion)
            .env("TEST_VIDEO_PUBLISHED", video_published.to_string());
        if require_video {
            status.arg("--require-livekit-video");
        }
        let output = status.output()?;
        let stdout = String::from_utf8(output.stdout)? + &String::from_utf8(output.stderr)?;
        assert_eq!(
            output.status.success(),
            !require_video || video_published,
            "{stdout}"
        );
        assert!(stdout.contains("Control group feedback: fresh"), "{stdout}");
        assert!(stdout.contains(message), "{stdout}");
    }
    shutdown.store(true, Ordering::Release);
    controller
        .join()
        .map_err(|_| "Stand-in controller panicked")?;
    Ok(())
}
