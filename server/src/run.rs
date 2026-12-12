use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use axum::{
    Json, Router,
    extract::{Path as UrlPath, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use hebbian_contracts::{ArmDescriptor, ControllerDescriptor};
use hebbian_rua_core::config::ControllerConfig;
use hebbian_rua_core::control_link::{Link, LinkHandle};
use hebbian_rua_core::control_loop::{
    ArmSetup, Report, TrajectoryTracking, run_arms, validate_group_frequency, validate_group_pacing,
};
use hebbian_rua_core::controller_service::{ControllerConnection, controller_connection_closed};
use hebbian_rua_core::controller_transport::ControllerInstanceId;
use hebbian_rua_core::motion_authority::MotionAuthority;
use hebbian_rua_core::plant::{CommunicationFailure, NoPhysicsStandIn, Pacing, Plant};
use hebbian_rua_core::server_api::{self, HttpListener, HttpScope};
use hebbian_rua_core::sim_plant::SocketPlant;
use hebbian_rua_server::controller_grpc::{connect_controller, wire};
use hebbian_rua_server::controller_process::{
    ControllerLaunch, ENROLLED_CONTROLLER_RETRY, PlantSelection, supervise_enrolled_controller,
};
use hebbian_rua_server::controller_supervisor;
use hebbian_rua_server::run_telemetry::{self, LiveRunStore};
use hebbian_rua_server::web::{self, WebSettings};
use signal_hook::consts::{SIGINT, SIGTERM};
use uuid::Uuid;

use crate::commands::ControllerArguments;
use crate::controller_backend::{Backend, ControllerPlant, backend_for};
use crate::controller_connection::{
    ControllerTarget, claim_saved_connection, default_connection_file,
};
use crate::controller_setup::load_config;
use crate::timing::print_timing;

// CONSTRAINT: The first termination signal requests clean shutdown; a second exits immediately
// if the loop cannot stop.
fn shutdown_flag() -> anyhow::Result<Arc<AtomicBool>> {
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register_conditional_shutdown(
            signal,
            1,
            Arc::clone(&shutdown_requested),
        )?;
        signal_hook::flag::register(signal, Arc::clone(&shutdown_requested))?;
    }
    Ok(shutdown_requested)
}

pub(crate) struct ConfiguredArm {
    pub name: hebbian_rua_core::profile::ArmName,
    pub config: ControllerConfig,
    pub config_path: PathBuf,
}

pub(crate) fn load_arms(arms: &[(String, PathBuf)]) -> anyhow::Result<Vec<ConfiguredArm>> {
    arms.iter()
        .map(|(name, path)| {
            Ok(ConfiguredArm {
                name: name.parse()?,
                config: load_config(path)?,
                config_path: path.clone(),
            })
        })
        .collect()
}

type ControllerArm = ArmSetup<Box<dyn ControllerPlant>>;

fn arm_setup(
    arm: &ConfiguredArm,
    plant: Box<dyn ControllerPlant>,
    tracking: TrajectoryTracking,
    verify_torque: bool,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<(ControllerArm, Link)> {
    let (link, endpoint) = Link::for_controller(&arm.config, Arc::clone(control));
    let mut setup = ArmSetup::new(
        arm.name.as_str().to_owned(),
        arm.config.clone(),
        plant,
        endpoint,
    )
    .with_trajectory_tracking(tracking);
    setup.inspect_startup(verify_torque)?;
    Ok((setup, link))
}

fn simulator_setups(
    arms: &[ConfiguredArm],
    directory: &Path,
    should_stop: impl Fn() -> bool,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<Vec<(ControllerArm, Link)>> {
    // INVARIANT: Every arm's plant socket exists before the first accept, so a
    // simulator serving several arms can connect to all of them at once.
    let mut listeners = Vec::new();
    for arm in arms {
        let name = arm.name.as_str();
        let plant_path = directory.join(format!("{name}.plant.sock"));
        let _ = std::fs::remove_file(&plant_path);
        let listener = UnixListener::bind(&plant_path)
            .with_context(|| format!("Cannot listen on {}", plant_path.display()))?;
        listeners.push((arm, listener));
    }
    let mut setups = Vec::new();
    for (arm, listener) in listeners {
        let name = arm.name.as_str();
        let config = &arm.config;
        let timeouts = config
            .simulator_timeouts()
            .context("An arm on a simulator needs a sim_plant section")?;
        tracing::info!(arm = name, "Waiting for the simulator to connect");
        let plant = SocketPlant::accept(
            &listener,
            &config.driven_joints,
            config.joint_count,
            timeouts,
            &should_stop,
        )
        .with_context(|| format!("Arm {name}'s simulator"))?;
        setups.push(arm_setup(
            arm,
            Box::new(plant),
            TrajectoryTracking::Unadjusted,
            false,
            control,
        )?);
    }
    Ok(setups)
}

fn hardware_backends(arms: &[ConfiguredArm]) -> anyhow::Result<Vec<&'static Backend>> {
    // ROBOT-SAFETY: Refuse invalid hardware configuration before opening any bus or controller session.
    arms.iter()
        .map(|arm| {
            backend_for(&arm.config)
                .and_then(|backend| backend.context("Hardware needs a backend or feetech section"))
                .with_context(|| format!("Arm {}", arm.name.as_str()))
        })
        .collect()
}

fn hardware_setups(
    arms: &[ConfiguredArm],
    backends: &[&Backend],
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<Vec<(ControllerArm, Link)>> {
    arms.iter()
        .zip(backends)
        .map(|(arm, backend)| {
            let plant = backend
                .open(&arm.config, &arm.config_path)
                .with_context(|| format!("Arm {} hardware", arm.name.as_str()))?;
            arm_setup(
                arm,
                plant,
                backend.trajectory_tracking,
                backend.is_powered(),
                control,
            )
        })
        .collect()
}

fn no_physics_setups(
    arms: &[ConfiguredArm],
    plant_lag_seconds: f64,
    control: &Arc<MotionAuthority>,
) -> anyhow::Result<Vec<(ControllerArm, Link)>> {
    let mut setups = Vec::new();
    for arm in arms {
        let config = &arm.config;
        let start: Vec<f64> = config
            .lower_limits
            .iter()
            .zip(&config.upper_limits)
            .map(|(lower, upper)| 0.0_f64.clamp(*lower, *upper))
            .collect();
        let mut plant = NoPhysicsStandIn::at(start, plant_lag_seconds);
        if let Some(gripper) = &config.gripper {
            plant = plant
                .with_gripper(0.0_f64.clamp(gripper.minimum_radians(), gripper.maximum_radians()));
        }
        setups.push(arm_setup(
            arm,
            Box::new(plant),
            TrajectoryTracking::Unadjusted,
            false,
            control,
        )?);
    }
    Ok(setups)
}

fn validate_arms(arms: &[ConfiguredArm]) -> anyhow::Result<()> {
    ensure!(!arms.is_empty(), "At least one arm is required");
    hebbian_rua_core::profile::validate_arm_names(arms.iter().map(|arm| arm.name.as_str()))
}

pub(crate) enum ControllerDeployment {
    Local(PlantSelection),
    Remote(Box<controller_supervisor::RemoteControllerListener>),
}

impl ControllerDeployment {
    fn start(
        self,
        group: Arc<str>,
        arms: Vec<(String, PathBuf)>,
        session: hebbian_rua_core::controller_bridge::ServerSession,
        links: BTreeMap<String, Arc<Link>>,
        motion_authority: Arc<MotionAuthority>,
        shutdown: Arc<AtomicBool>,
    ) -> anyhow::Result<(
        controller_supervisor::ControllerSupervisor,
        std::thread::JoinHandle<()>,
    )> {
        match self {
            Self::Local(plant) => Ok(controller_supervisor::start(
                group,
                ControllerLaunch {
                    executable: hebbian_rua_core::running_executable_for_child()?,
                    arms,
                    plant,
                },
                session,
                links,
                motion_authority,
                shutdown,
            )),
            Self::Remote(configuration) => controller_supervisor::start_remote(
                group,
                *configuration,
                arms,
                session,
                links,
                motion_authority,
                shutdown,
            ),
        }
    }
}

pub(crate) struct ControllerGroup {
    pub name: String,
    pub arms: Vec<ConfiguredArm>,
    pub deployment: ControllerDeployment,
}

fn start_controller_groups(
    groups: Vec<ControllerGroup>,
    archive: Option<&recordings::RecordingArchive>,
    shutdown: &Arc<AtomicBool>,
) -> anyhow::Result<ControllerGroups> {
    let motion_authority = Arc::new(MotionAuthority::for_controller_groups(
        groups.iter().map(|group| Arc::from(group.name.as_str())),
    ));
    let mut running = ControllerGroups {
        motion_authority: Arc::clone(&motion_authority),
        supervisors: BTreeMap::new(),
        threads: Vec::new(),
        links: BTreeMap::new(),
        shutdown: Arc::clone(shutdown),
    };
    for mut group in groups {
        let name: Arc<str> = Arc::from(group.name.as_str());
        let mut links = BTreeMap::new();
        let mut handoffs = BTreeMap::new();
        let mut assignments = Vec::new();
        if let ControllerDeployment::Remote(configuration) = &mut group.deployment {
            configuration.trace_archive = archive.map(recordings::RecordingArchive::traces);
            configuration.trace_directories = group
                .arms
                .iter()
                .map(|arm| {
                    let name = arm.name.as_str();
                    (
                        name.to_owned(),
                        arm.config.arm_trace_directory(name, group.arms.len()),
                    )
                })
                .collect();
        }
        for arm in group.arms {
            let arm_name = arm.name.as_str().to_owned();
            let (link, handoff) = Link::for_server_group(
                &arm.config,
                Arc::clone(&motion_authority),
                Arc::clone(&name),
            )?;
            let link = Arc::new(link);
            handoffs.insert(arm_name.clone(), handoff);
            links.insert(arm_name.clone(), Arc::clone(&link));
            running.links.insert(arm_name.clone(), link);
            assignments.push((arm_name, arm.config_path));
        }
        let session = hebbian_rua_core::controller_bridge::ServerSession::new(handoffs);
        let (supervisor, thread) = group
            .deployment
            .start(
                name,
                assignments,
                session,
                links,
                Arc::clone(&motion_authority),
                Arc::clone(shutdown),
            )
            .with_context(|| format!("Controller group {}", group.name))?;
        running.supervisors.insert(group.name, supervisor);
        running.threads.push(thread);
    }
    Ok(running)
}

struct ControllerGroups {
    motion_authority: Arc<MotionAuthority>,
    supervisors: BTreeMap<String, controller_supervisor::ControllerSupervisor>,
    threads: Vec<std::thread::JoinHandle<()>>,
    links: BTreeMap<String, Arc<Link>>,
    shutdown: Arc<AtomicBool>,
}

impl ControllerGroups {
    fn join(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Drop for ControllerGroups {
    fn drop(&mut self) {
        self.join();
        for link in std::mem::take(&mut self.links).into_values() {
            if let Ok(link) = Arc::try_unwrap(link) {
                link.close();
            }
        }
    }
}

pub(crate) struct ApiDeployment {
    pub group_scope: Option<String>,
    pub groups: Vec<ControllerGroup>,
    pub web: WebSettings,
    pub media: crate::media::MediaPlan,
}

struct RunningApi {
    topology: Vec<ControllerDescriptor>,
    prefix: Option<String>,
    trace_directories: Vec<PathBuf>,
    controllers: ControllerGroups,
    web: WebSettings,
    media: crate::media::MediaPlan,
}

fn configured_recording_archive(
    group: Option<&str>,
) -> anyhow::Result<Option<recordings::RecordingArchive>> {
    let Some(account) = std::env::var_os("RUA_RECORDING_AZURE_ACCOUNT") else {
        return Ok(None);
    };
    let account = account
        .into_string()
        .map_err(|_| anyhow::anyhow!("Invalid Azure storage account"))?;
    let container = std::env::var("RUA_RECORDING_AZURE_CONTAINER")
        .context("Set RUA_RECORDING_AZURE_CONTAINER to archive recordings")?;
    let namespace = std::env::var("RUA_RECORDING_NAMESPACE")
        .context("Set RUA_RECORDING_NAMESPACE to archive recordings")?;
    let namespace = group.map_or_else(
        || format!("{namespace}/root"),
        |group| format!("{namespace}/groups/{group}"),
    );
    Ok(Some(recordings::RecordingArchive::azure(
        &account, &container, &namespace,
    )?))
}

impl RunningApi {
    fn start(mut deployment: ApiDeployment, shutdown: &Arc<AtomicBool>) -> anyhow::Result<Self> {
        deployment.web.recording_archive =
            configured_recording_archive(deployment.group_scope.as_deref())?;
        let trace_directories = deployment
            .groups
            .iter()
            .flat_map(|group| {
                server_api::controller_trace_directories(
                    group
                        .arms
                        .iter()
                        .map(|arm| (arm.name.as_str(), &arm.config)),
                )
            })
            .collect::<Vec<_>>();
        let topology = deployment
            .groups
            .iter()
            .map(|group| ControllerDescriptor {
                id: group.name.clone(),
                arm_ids: group
                    .arms
                    .iter()
                    .map(|arm| arm.name.as_str().into())
                    .collect(),
            })
            .collect();
        Ok(Self {
            topology,
            prefix: deployment.group_scope.map(|name| format!("/groups/{name}")),
            trace_directories: server_api::trace_directories(
                trace_directories.iter().map(PathBuf::as_path),
            ),
            controllers: start_controller_groups(
                deployment.groups,
                deployment.web.recording_archive.as_ref(),
                shutdown,
            )?,
            web: deployment.web,
            media: deployment.media,
        })
    }

    fn url(&self, bound: std::net::SocketAddr) -> String {
        format!(
            "{}{}",
            web::local_http_url(bound),
            self.prefix.as_deref().unwrap_or("")
        )
    }

    fn mount(
        &self,
        runtime: &tokio::runtime::Handle,
        address: std::net::SocketAddr,
        capabilities: web::MediaCapabilities,
    ) -> anyhow::Result<(axum::Router, web::Mounted)> {
        let live_run = Arc::new(LiveRunStore::default());
        let scope = HttpScope::new(
            runtime,
            self.trace_directories.clone(),
            live_run.clone(),
            Arc::clone(&self.controllers.shutdown),
        );
        if let Some(archive) = &self.web.recording_archive {
            scope.attach_trace_archive(archive.traces());
        }
        let availability: Vec<_> = self
            .controllers
            .supervisors
            .values()
            .map(controller_supervisor::ControllerSupervisor::availability_reader)
            .collect();
        let (routes, mounted) = web::mount_at_url(
            runtime,
            self.url(address),
            self.web.clone(),
            capabilities,
            move || availability.iter().all(|available| available()),
        );
        let recording = mounted.recording.clone();
        let active_recording = move || recording.active_recording();
        if let Some(database_url) = std::env::var_os("RUA_HISTORY_DATABASE_URL") {
            let database_url = database_url
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid Postgres history connection settings"))?;
            let namespace = std::env::var("RUA_HISTORY_NAMESPACE")
                .context("Set RUA_HISTORY_NAMESPACE for Postgres history")?;
            ensure!(
                !namespace.is_empty()
                    && namespace
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
                "RUA_HISTORY_NAMESPACE must contain only letters, digits, or hyphens",
            );
            let group = self.prefix.as_deref().unwrap_or("/");
            let _runtime = runtime.enter();
            scope.attach_postgres_job_history(
                &database_url,
                Arc::from(format!("{namespace}{group}")),
                active_recording,
            )?;
        } else {
            scope.attach_job_history(
                &self.web.recordings_directory.join("history.sqlite3"),
                active_recording,
            )?;
        }
        let recording = mounted.recording.clone();
        scope.attach_agent_task_observer(move |task_id, activity| {
            let recording = recording.clone();
            async move { recording.agent_task_activity(&task_id, activity).await }
        });
        for supervisor in self.controllers.supervisors.values() {
            supervisor.attach_recording(&mounted.recording);
        }
        let handles = self
            .controllers
            .links
            .iter()
            .map(|(name, link)| (name.clone(), link.handle()))
            .collect();
        mounted.attach_job_cameras(&scope);
        mounted.attach_arms(&handles);
        scope.attach_arms(handles, Arc::clone(&self.controllers.motion_authority));
        let routes = scope
            .routes()
            .merge(routes)
            .merge(run_telemetry::routes(live_run))
            .merge(controller_supervisor::group_router(
                self.controllers.supervisors.clone(),
            ));
        Ok((routes, mounted))
    }
}

fn discovery_routes(controllers: Vec<ControllerDescriptor>) -> Router {
    let controllers = Arc::new(controllers);
    Router::new()
        .route(
            "/v1/arms",
            get(
                |State(controllers): State<Arc<Vec<ControllerDescriptor>>>| async move {
                    Json(
                        controllers
                            .iter()
                            .flat_map(|controller| {
                                controller.arm_ids.iter().map(|arm_id| ArmDescriptor {
                                    id: arm_id.clone(),
                                    controller_id: controller.id.clone(),
                                })
                            })
                            .collect::<Vec<_>>(),
                    )
                },
            ),
        )
        .route(
            "/v1/controllers",
            get(
                |State(controllers): State<Arc<Vec<ControllerDescriptor>>>| async move {
                    Json(controllers.as_ref().clone())
                },
            ),
        )
        .with_state(controllers)
}

fn arm_state_routes(arms: BTreeMap<String, Arc<Link>>) -> Router {
    Router::new()
        .route(
            "/v1/arms/{arm_id}/state",
            get(
                |State(arms): State<Arc<BTreeMap<String, Arc<Link>>>>,
                 UrlPath(arm_id): UrlPath<String>| async move {
                    match arms.get(&arm_id) {
                        Some(link) => Json(server_api::arm_state(&arm_id, &link.handle()).await)
                            .into_response(),
                        None => (
                            StatusCode::NOT_FOUND,
                            Json(serde_json::json!({"detail": "Arm unavailable"})),
                        )
                            .into_response(),
                    }
                },
            ),
        )
        .with_state(Arc::new(arms))
}

#[derive(Clone)]
enum ControllerMembership {
    Optional(Arc<BTreeSet<String>>),
    Required(Arc<BTreeSet<String>>),
}

async fn check_expected_controller_arms(
    State(membership): State<ControllerMembership>,
    request: Request,
    next: Next,
) -> Response {
    // WHY: A private gateway can bind its authorization decision to the membership
    // of the running controller, including when the origin was reconfigured.
    let expected_memberships = request.headers().get_all("x-rua-expected-controller-arms");
    let mut expected_memberships = expected_memberships.iter();
    let controller_arms = match &membership {
        ControllerMembership::Optional(arms) | ControllerMembership::Required(arms) => arms,
    };
    let matches_membership = match expected_memberships.next() {
        None => matches!(membership, ControllerMembership::Optional(_)),
        Some(expected) => {
            expected_memberships.next().is_none()
                && serde_json::from_slice::<BTreeSet<String>>(expected.as_bytes())
                    .as_ref()
                    .ok()
                    == Some(controller_arms.as_ref())
        }
    };
    if !matches_membership {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail": "Controller membership changed"})),
        )
            .into_response();
    }
    next.run(request).await
}

pub(crate) fn run_supervised(
    deployments: Vec<ApiDeployment>,
    http_address: &str,
    capabilities: &web::MediaCapabilities,
) -> anyhow::Result<()> {
    let require_gateway_membership = match std::env::var("RUA_REQUIRE_CONTROLLER_MEMBERSHIP") {
        Ok(value) => value
            .parse::<bool>()
            .context("RUA_REQUIRE_CONTROLLER_MEMBERSHIP must be true or false")?,
        Err(std::env::VarError::NotPresent) => false,
        Err(error) => return Err(error).context("Read RUA_REQUIRE_CONTROLLER_MEMBERSHIP"),
    };
    let shutdown_requested = shutdown_flag()?;
    let mut apis = deployments
        .into_iter()
        .map(|deployment| RunningApi::start(deployment, &shutdown_requested))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let (server, mounted) = HttpListener::start(http_address, |runtime, bound| {
        let mut listener_routes = Router::new();
        if !require_gateway_membership {
            listener_routes = listener_routes
                .merge(discovery_routes(
                    apis.iter()
                        .flat_map(|api| api.topology.iter().cloned())
                        .collect(),
                ))
                .merge(arm_state_routes(
                    apis.iter()
                        .flat_map(|api| api.controllers.links.iter())
                        .map(|(id, link)| (id.clone(), Arc::clone(link)))
                        .collect(),
                ));
        }
        let mut mounted_apis = Vec::new();
        for api in &apis {
            let (routes, mounted) = api.mount(runtime, bound, capabilities.clone())?;
            if let [controller] = api.topology.as_slice() {
                let controller_arms =
                    Arc::new(controller.arm_ids.iter().cloned().collect::<BTreeSet<_>>());
                let controller_routes = routes
                    .clone()
                    .merge(discovery_routes(api.topology.clone()))
                    .merge(arm_state_routes(api.controllers.links.clone()));
                let canonical_membership = if require_gateway_membership {
                    ControllerMembership::Required(Arc::clone(&controller_arms))
                } else {
                    ControllerMembership::Optional(Arc::clone(&controller_arms))
                };
                listener_routes = listener_routes.nest(
                    &format!("/v1/controllers/{}", controller.id),
                    controller_routes
                        .clone()
                        .layer(middleware::from_fn_with_state(
                            canonical_membership,
                            check_expected_controller_arms,
                        )),
                );
                if let Some(prefix) = &api.prefix {
                    // WHY: The private legacy group mount also serves origin-local media and health.
                    listener_routes = listener_routes.nest(
                        prefix,
                        controller_routes.layer(middleware::from_fn_with_state(
                            ControllerMembership::Optional(controller_arms),
                            check_expected_controller_arms,
                        )),
                    );
                }
            }
            if api.prefix.is_none() {
                listener_routes = listener_routes.merge(routes);
            }
            mounted_apis.push(mounted);
        }
        Ok((listener_routes, mounted_apis))
    })?;
    let runtime = server.runtime_handle();
    let media = apis
        .iter()
        .map(|api| {
            crate::media::MediaSupervisor::start(
                &runtime,
                &api.media,
                &api.url(server.local_address()),
                &api.web.media_status,
                capabilities.remote_cameras(),
            )
        })
        .collect::<Vec<_>>();
    // CONSTRAINT: Launchers read the bound address from this startup announcement.
    eprintln!("HTTP on http://{}", server.local_address());
    while !shutdown_requested.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(50));
    }
    for api in &mut apis {
        api.controllers.join();
    }
    runtime.block_on(async {
        for mounted in mounted {
            mounted.recording.shutdown().await;
        }
        for media in media {
            media.shutdown().await;
        }
    });
    server.close();
    Ok(())
}

pub(crate) fn run_controller(arguments: ControllerArguments) -> anyhow::Result<()> {
    let ControllerArguments {
        arms,
        server_endpoint,
        pair,
        connection_file,
        server_pid,
        instance,
        socket_directory,
        plant_lag_seconds,
        hardware,
        managed_child,
    } = arguments;
    let connection_file = if pair || server_endpoint.is_none() {
        Some(connection_file.map_or_else(default_connection_file, Ok)?)
    } else {
        connection_file
    };
    if let Some(path) = connection_file
        .as_deref()
        .filter(|_| !managed_child && (pair || server_endpoint.is_none()))
    {
        ensure!(
            arms.is_empty() && server_pid.is_none() && instance.is_none(),
            "A saved connection uses the server's arm assignment"
        );
        let _connection_lock = claim_saved_connection(path, pair, server_endpoint)?;
        return supervise_enrolled(
            path,
            socket_directory.as_deref(),
            plant_lag_seconds,
            hardware,
        );
    }
    let target = ControllerTarget::load(server_endpoint, instance, connection_file)?;
    let result = run_configured(
        &arms,
        &target,
        server_pid,
        socket_directory,
        plant_lag_seconds,
        hardware,
        managed_child,
    );
    retry_connection(result, managed_child)
}

fn supervise_enrolled(
    connection_file: &Path,
    socket_directory: Option<&Path>,
    plant_lag_seconds: f64,
    hardware: bool,
) -> anyhow::Result<()> {
    let shutdown = shutdown_flag()?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .arg("controller")
        .arg("--managed-child")
        .arg("--connection-file")
        .arg(connection_file)
        .arg("--plant-lag-seconds")
        .arg(plant_lag_seconds.to_string());
    if let Some(directory) = socket_directory {
        command.arg("--socket-directory").arg(directory);
    }
    if hardware {
        command.arg("--hardware");
    }
    supervise_enrolled_controller(&mut command, &shutdown)
}

fn is_retryable_startup_failure(error: &anyhow::Error) -> bool {
    error.is::<crate::controller_setup::MissingUsbAdapter>()
        || error.is::<CommunicationFailure>()
        || error.is::<tonic::transport::Error>()
        || error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<tonic::Status>().is_some_and(|status| {
            matches!(
                status.code(),
                tonic::Code::Unavailable
                    | tonic::Code::DeadlineExceeded
                    | tonic::Code::AlreadyExists
                    | tonic::Code::Aborted
            )
        })
}

fn retry_connection(result: anyhow::Result<()>, managed: bool) -> anyhow::Result<()> {
    if let Err(error) = &result
        && managed
        && is_retryable_startup_failure(error)
    {
        eprintln!("Controller will retry: {error:#}");
        std::process::exit(ENROLLED_CONTROLLER_RETRY);
    }
    result
}

type ControllerSocket =
    hebbian_rua_controller_cloud::GrpcConnection<wire::ServerFrame, wire::ControllerFrame>;

struct ConnectedController {
    target: ControllerTarget,
    arms: BTreeMap<String, LinkHandle>,
    configuration_id: Uuid,
    managed: bool,
    runtime: tokio::runtime::Handle,
    stop_socket: Arc<Mutex<ControllerSocket>>,
    shutting_down: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
}

impl ConnectedController {
    fn stopping(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
            || self.shutdown_requested.load(Ordering::Acquire)
    }

    fn serve(self, socket: ControllerSocket) {
        let result = hebbian_rua_core::controller_service::serve_controller(
            socket,
            self.target.instance,
            &self.arms,
            &self.shutdown_requested,
        );
        if self.stopping() {
            return;
        }
        tracing::error!(?result, "Server connection lost");
        let result = match result {
            Err(error) if self.managed && controller_connection_closed(&error) => {
                self.reconnect_while_holding()
            }
            _ => self.exit_to_guard(),
        };
        if !self.stopping() {
            tracing::warn!(?result, "Powered reconnect ended");
            self.exit_to_guard();
        }
    }

    fn reconnect_while_holding(&self) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        std::thread::scope(|scope| {
            // ROBOT-SAFETY: Stop all arms before waiting for any one arm to settle.
            let settling: Vec<_> = self
                .arms
                .iter()
                .map(|(name, arm)| {
                    (
                        name,
                        scope.spawn(move || arm.settle_for_controller_reconnect(deadline)),
                    )
                })
                .collect();
            for (name, readiness) in settling {
                ensure!(
                    matches!(readiness.join(), Ok(true)),
                    "Arm {name} did not settle for reconnect"
                );
            }
            Ok::<_, anyhow::Error>(())
        })?;
        let reconnect_instance = ControllerInstanceId(*Uuid::new_v4().as_bytes());
        let socket = self.runtime.block_on(async {
            tokio::time::timeout(
                deadline.saturating_duration_since(Instant::now()),
                connect_controller(
                    self.target.endpoint.clone(),
                    &self.target.credential,
                    reconnect_instance,
                    self.arms.keys().cloned().collect(),
                    self.configuration_id,
                ),
            )
            .await?
        })?;
        {
            let mut stop_socket = self
                .stop_socket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.stopping() {
                socket.close()?;
                return Ok(());
            }
            *stop_socket = socket.duplicate()?;
        }
        hebbian_rua_core::controller_service::serve_controller(
            socket,
            reconnect_instance,
            &self.arms,
            &self.shutdown_requested,
        )?;
        Ok(())
    }

    fn exit_to_guard(&self) -> ! {
        // ROBOT-SAFETY: The guard takes over after the controller exits.
        std::process::exit(if self.managed {
            ENROLLED_CONTROLLER_RETRY
        } else {
            1
        });
    }
}

fn run_connected(
    setups: &mut [ControllerArm],
    links: &[Link],
    target: &ControllerTarget,
    configuration_id: Uuid,
    managed: bool,
    connection: (tokio::runtime::Runtime, ControllerSocket),
    shutdown_requested: &Arc<AtomicBool>,
) -> anyhow::Result<Vec<(String, Report)>> {
    validate_group_pacing(
        setups
            .iter()
            .map(|setup| (setup.name.as_str(), setup.plant().pacing())),
    )?;
    let (runtime, socket) = connection;
    let arms: BTreeMap<String, LinkHandle> = setups
        .iter()
        .zip(links)
        .map(|(setup, link)| (setup.name.clone(), link.handle()))
        .collect();
    let stop_socket = Arc::new(Mutex::new(socket.duplicate()?));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let session = ConnectedController {
        target: target.clone(),
        arms,
        configuration_id,
        managed,
        runtime: runtime.handle().clone(),
        stop_socket: Arc::clone(&stop_socket),
        shutting_down: Arc::clone(&shutting_down),
        shutdown_requested: Arc::clone(shutdown_requested),
    };
    let service = std::thread::spawn(move || session.serve(socket));
    let mut trace_directories = Vec::new();
    let trace_shipping = if target.endpoint.uri().scheme_str() == Some("https") {
        let arm_count = setups.len();
        for setup in &mut *setups {
            let directory = crate::controller_trace_shipping::spool(
                target,
                Path::new(&setup.config.trace_directory),
                &setup.name,
            );
            setup
                .config
                .set_trace_directory(directory.to_string_lossy().into_owned());
            trace_directories.push((
                setup.name.clone(),
                setup.config.arm_trace_directory(&setup.name, arm_count),
            ));
        }
        Some(
            runtime.spawn(crate::controller_trace_shipping::keep_shipping(
                target.clone(),
                trace_directories.clone(),
            )),
        )
    } else {
        None
    };
    let reports = run_arms(setups, None, shutdown_requested);
    shutting_down.store(true, Ordering::Release);
    let _ = stop_socket
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .close();
    let _ = service.join();
    if let Some(trace_shipping) = trace_shipping {
        trace_shipping.abort();
        runtime.block_on(async {
            let _ = trace_shipping.await;
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                hebbian_rua_server::controller_grpc::ship_controller_traces(
                    &target.endpoint,
                    &target.credential,
                    &trace_directories,
                ),
            )
            .await;
        });
    }
    Ok(reports)
}

fn connect_for_startup(
    target: &ControllerTarget,
    arms: &[ConfiguredArm],
    configuration_id: Uuid,
) -> anyhow::Result<(tokio::runtime::Runtime, ControllerSocket)> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let socket = runtime.block_on(connect_controller(
        target.endpoint.clone(),
        &target.credential,
        target.instance,
        arms.iter()
            .map(|arm| arm.name.as_str().to_owned())
            .collect(),
        configuration_id,
    ))?;
    Ok((runtime, socket))
}

fn wait_for_hardware(
    arms: &[ConfiguredArm],
    backends: &[&Backend],
    control: &Arc<MotionAuthority>,
    target: &ControllerTarget,
    socket: &mut ControllerSocket,
    managed: bool,
    shutdown: &AtomicBool,
) -> anyhow::Result<Option<Vec<(ControllerArm, Link)>>> {
    use hebbian_rua_core::controller_transport::{ControllerEvent, ControllerMessage};
    while !shutdown.load(Ordering::Acquire) {
        match hardware_setups(arms, backends, control) {
            Ok(setups) => return Ok(Some(setups)),
            Err(error)
                if managed && error.is::<hebbian_rua_core::plant::CommunicationFailure>() =>
            {
                let event = hebbian_contracts::Event::ControllerUnavailable {
                    reason: format!("Waiting for motor feedback: {error:#}"),
                };
                // CONSTRAINT: The startup report describes the group and is routed through one assigned arm.
                socket.send_message(
                    target.instance,
                    &ControllerMessage::Event(ControllerEvent::new(
                        arms[0].name.as_str().to_owned(),
                        event,
                    )),
                )?;
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn run_configured(
    arm_arguments: &[(String, PathBuf)],
    target: &ControllerTarget,
    server_pid: Option<u32>,
    socket_directory: Option<PathBuf>,
    plant_lag_seconds: f64,
    hardware: bool,
    managed: bool,
) -> anyhow::Result<()> {
    ensure!(
        plant_lag_seconds.is_finite() && plant_lag_seconds > 0.0,
        "--plant-lag-seconds must be positive"
    );
    let shutdown_requested = shutdown_flag()?;
    let downloaded = if arm_arguments.is_empty() {
        ensure!(
            target.endpoint.uri().scheme_str() == Some("https"),
            "Fetching arm configuration requires HTTPS"
        );
        let downloaded = crate::controller_setup::download_arms(
            &target.endpoint,
            &target.credential,
            managed.then_some(shutdown_requested.as_ref()),
        );
        if shutdown_requested.load(Ordering::Acquire) {
            return Ok(());
        }
        Some(downloaded?)
    } else {
        None
    };
    let configuration_id = match &downloaded {
        Some(bundle) => bundle.id,
        None => hebbian_rua_server::controller_bootstrap::local_configuration_id(arm_arguments)?,
    };
    let arms = load_arms(
        downloaded
            .as_ref()
            .map_or(arm_arguments, |bundle| bundle.arms.as_slice()),
    )?;
    let hardware = hardware
        || downloaded.is_some()
            && arms.iter().any(|arm| {
                let input = arm.config.clone().into_input();
                input.feetech.is_some() || input.backend.is_some()
            });
    let arms = arms.as_slice();
    validate_arms(arms)?;
    validate_group_frequency(arms.iter().map(|arm| (arm.name.as_str(), &arm.config)))?;
    let control = Arc::new(MotionAuthority::new());
    let uses_simulator = |arm: &ConfiguredArm| arm.config.simulator_timeouts().is_some();
    let (setups_and_links, connection) = if arms.iter().any(uses_simulator) {
        ensure!(
            !hardware && arms.iter().all(uses_simulator),
            "Arms with a sim_plant section cannot share a controller with arms on other plants"
        );
        validate_group_pacing(arms.iter().filter_map(|arm| {
            let timing = arm.config.simulator_timeouts()?;
            Some((arm.name.as_str(), Pacing::simulator(timing.real_time)))
        }))?;
        let directory = socket_directory
            .context("Arms on a simulator need --socket-directory for their plant sockets")?;
        let setups = simulator_setups(
            arms,
            &directory,
            || {
                shutdown_requested.load(Ordering::Acquire)
                    || server_pid.is_some_and(|pid| std::os::unix::process::parent_id() != pid)
            },
            &control,
        )?;
        (setups, connect_for_startup(target, arms, configuration_id)?)
    } else if hardware {
        let backends = hardware_backends(arms)?;
        let mut transport = connect_for_startup(target, arms, configuration_id)?;
        let Some(setups) = wait_for_hardware(
            arms,
            &backends,
            &control,
            target,
            &mut transport.1,
            managed,
            &shutdown_requested,
        )?
        else {
            return Ok(());
        };
        (setups, transport)
    } else {
        (
            no_physics_setups(arms, plant_lag_seconds, &control)?,
            connect_for_startup(target, arms, configuration_id)?,
        )
    };

    let (mut setups, links): (Vec<_>, Vec<_>) = setups_and_links.into_iter().unzip();
    let reports = run_connected(
        &mut setups,
        &links,
        target,
        configuration_id,
        managed,
        connection,
        &shutdown_requested,
    )?;
    report_controller_shutdown(setups, links, &reports);
    Ok(())
}

fn report_controller_shutdown(
    setups: Vec<ControllerArm>,
    links: Vec<Link>,
    reports: &[(String, Report)],
) {
    for ((setup, link), (name, report)) in setups.into_iter().zip(links).zip(reports) {
        print_timing(name, report, setup.plant().bus_timing());
        link.close();
    }
}
