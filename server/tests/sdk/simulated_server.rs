use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use hebbian_rua::{Error, RuaClient};
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::control_loop::{ControlGroupSetup, run_control_groups};
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_controller::plant::Plant;
use hebbian_rua_core::runtime::JobRuntime;
use hebbian_rua_core::server_api::{HttpListener, HttpScope};
use hebbian_rua_server::media_status::MediaStatus;
use hebbian_rua_server::profile::{JointLimitSource, controller_config, load_robot_profile};
use hebbian_rua_server::run_telemetry::LiveRunStore;
use hebbian_rua_server::web::{self, WebSettings};

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const CONTROL_GROUP: &str = "arm";
pub const REST: [f64; 5] = [0.0, -0.5, 0.5, 0.0, 0.0];
pub const SIMULATED_ROBOT_ID: &str = "00000000-0000-4000-8000-00000000a11a";

fn robot_api(robot_routes: axum::Router) -> axum::Router {
    let robot = serde_json::json!({
        "id": SIMULATED_ROBOT_ID,
        "workspace_id": "00000000-0000-4000-8000-000000000001",
        "alias": null,
        "location_name": null,
        "control_groups": [],
        "cameras": null,
        "readiness": "ready",
        "reservation": "available",
        "can_control": true
    });
    let listed = robot.clone();
    axum::Router::new()
        .route(
            "/v1/robots",
            axum::routing::get(move || async move { axum::Json(serde_json::json!([listed])) }),
        )
        .route(
            &format!("/v1/robots/{SIMULATED_ROBOT_ID}"),
            axum::routing::get(move || async move { axum::Json(robot) }),
        )
        .nest(&format!("/v1/robots/{SIMULATED_ROBOT_ID}"), robot_routes)
}

// CONSTRAINT: The profile loader requires a LeRobot calibration for every configured motor.
fn write_calibration(root: &Path) -> TestResult {
    let directory = root.join("robots").join("so_follower");
    std::fs::create_dir_all(&directory)?;
    let entries: serde_json::Map<String, serde_json::Value> = (1..=6)
        .map(|id| {
            (
                format!("motor_{id}"),
                serde_json::json!({"id": id, "drive_mode": 0, "homing_offset": 0, "range_min": 100, "range_max": 4000}),
            )
        })
        .collect();
    std::fs::write(
        directory.join("arm.json"),
        serde_json::Value::Object(entries).to_string(),
    )?;
    Ok(())
}

fn simulated_web_settings(media_address: Option<std::net::SocketAddr>) -> WebSettings {
    WebSettings {
        local_cameras_only: true,
        camera_publish_issuer: hebbian_rua_server::web::CameraPublishIssuer::AllowLocal,
        recordings_directory: std::env::temp_dir(),
        recording_archive: None,
        enable_recording: false,
        media_address,
        disable_camera_forwarding: false,
        media_executable: "unused".into(),
        room: None,
        shared_cameras: std::collections::BTreeMap::new(),
        camera_page_url: web::DEFAULT_CAMERA_PAGE_URL.into(),
        media_status: MediaStatus::default(),
    }
}

pub struct SimulatedServer {
    server: Option<HttpListener>,
    shutdown: Arc<AtomicBool>,
    loop_thread: Option<JoinHandle<()>>,
    pub url: String,
    pub robot_url: String,
    pub trace_directory: PathBuf,
}

impl SimulatedServer {
    pub async fn start<P: Plant + Send + 'static>(
        profiles: &Path,
        control_group_names: &[&str],
        create_plant: impl Fn() -> P + Send + 'static,
        routes: axum::Router,
        media_address: Option<std::net::SocketAddr>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "hebbian-rua-simulated-server-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&directory);
        write_calibration(&directory)?;
        let profile = load_robot_profile(profiles, "so101")?;
        let mut config = controller_config(
            &profile,
            CONTROL_GROUP,
            JointLimitSource::Urdf,
            Some(&directory),
        )?
        .into_input();
        config.backend = None;
        config.guard = None;
        config.enable_checks = None;
        let trace_directory = directory.join("traces");
        config.trace_directory = trace_directory.to_string_lossy().into_owned();
        let shared_motion_authority = Arc::new(MotionAuthority::new());
        let links = control_group_names
            .iter()
            .enumerate()
            .map(|(position, name)| {
                let mut config = config.clone();
                if control_group_names.len() > 1 {
                    config.base_pose = Some(hebbian_rua::contracts::BasePose {
                        position_meters: [0.0, f64::from(u32::try_from(position)?), 0.0],
                        yaw_radians: 0.0,
                    });
                }
                let config = hebbian_rua_controller::config::ControllerConfig::try_from(config)?;
                let (link, endpoint) = Link::new(&config, Arc::clone(&shared_motion_authority))?;
                Ok(((*name).to_owned(), config, link, endpoint))
            })
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
        let trace_directories = hebbian_rua_core::server_api::controller_trace_directories(
            links
                .iter()
                .map(|(name, config, _, _)| (name.as_str(), config)),
        );
        let (server, (job_runtime, mounted)) = tokio::task::spawn_blocking(move || {
            HttpListener::start("127.0.0.1:0", |runtime, address| {
                let job_runtime = JobRuntime::new(runtime, Arc::default());
                let scope = HttpScope::new(
                    Arc::clone(&job_runtime),
                    trace_directories,
                    Arc::new(LiveRunStore::default()),
                );
                let (web_routes, web) = web::mount(
                    runtime,
                    address,
                    simulated_web_settings(media_address),
                    web::MediaCapabilities::LocalOnly,
                    || true,
                );
                let robot_routes = scope.routes().merge(routes.fallback_service(web_routes));
                Ok((robot_api(robot_routes), (job_runtime, web)))
            })
        })
        .await??;
        job_runtime.attach_job_history(
            &directory.join("history.sqlite3"),
            hebbian_rua_core::runtime::HistorySources::none(),
        )?;
        let handles = links
            .iter()
            .map(|(name, _, link, _)| (name.clone(), link.handle()))
            .collect();
        mounted.attach_job_cameras(&job_runtime);
        mounted.attach_control_groups(&handles);
        job_runtime.attach_control_groups(handles, shared_motion_authority);
        let shutdown = Arc::new(AtomicBool::new(false));
        let loop_shutdown = Arc::clone(&shutdown);
        let loop_thread = std::thread::spawn(move || {
            let (mut setups, links): (Vec<_>, Vec<_>) = links
                .into_iter()
                .map(|(name, config, link, endpoint)| {
                    (
                        ControlGroupSetup::new(name, config, create_plant(), endpoint),
                        link,
                    )
                })
                .unzip();
            run_control_groups(&mut setups, Some(Duration::from_secs(120)), &loop_shutdown);
            for link in links {
                link.close();
            }
        });
        let url = format!("http://{}", server.local_address());
        let server = Self {
            server: Some(server),
            shutdown,
            loop_thread: Some(loop_thread),
            robot_url: format!("{url}/v1/robots/{SIMULATED_ROBOT_ID}"),
            url,
            trace_directory,
        };
        server.wait_until_ready().await?;
        Ok(server)
    }

    async fn wait_until_ready(&self) -> Result<(), Error> {
        // WHY: The listener can accept connections before the server publishes its first snapshot.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match self.connect().await {
                    Ok(_) => return Ok(()),
                    Err(Error::Connection(_)) => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout("the simulated server's first snapshot"))?
    }

    // CONSTRAINT: The server refuses commands until every control group has reported feedback.
    pub async fn connect(&self) -> Result<RuaClient, Error> {
        let server = RuaClient::connect(&self.url).await?;
        server
            .wait_for_state(|state| {
                state
                    .control_groups
                    .iter()
                    .all(|control_group| control_group.sampled_unix_nano.is_some())
            })
            .await?;
        Ok(server)
    }
}

impl Drop for SimulatedServer {
    // CONSTRAINT: The server owns a runtime, which cannot be dropped inside an async test.
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let server = self.server.take();
        let loop_thread = self.loop_thread.take();
        let _ = std::thread::spawn(move || {
            drop(server);
            if let Some(loop_thread) = loop_thread {
                let _ = loop_thread.join();
            }
        })
        .join();
    }
}
