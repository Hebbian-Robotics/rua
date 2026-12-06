use std::collections::BTreeMap;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use hebbian_rua_core::config::ControllerConfig;
use hebbian_rua_core::control_link::{Link, LinkHandle};
use hebbian_rua_core::control_loop::{ArmSetup, Report, TrajectoryTracking, run_arms};
use hebbian_rua_core::controller_service::ControllerConnection;
use hebbian_rua_core::controller_transport::ControllerInstanceId;
use hebbian_rua_core::lease::{LEASE, Lease};
use hebbian_rua_core::plant::{NoPhysicsStandIn, Plant};
use hebbian_rua_core::server_api::{self, HttpServer};
use hebbian_rua_core::sim_plant::SocketPlant;
use hebbian_rua_core::so101::driver::{
    HardwarePlant, hardware_bus_timing, open_hardware_plant, validate_hardware_config,
};
use hebbian_rua_server::controller_grpc::connect_controller;
use hebbian_rua_server::controller_process::{ControllerLaunch, PlantSelection};
use hebbian_rua_server::controller_supervisor;
use hebbian_rua_server::run_telemetry::{self, LiveRunStore};
use hebbian_rua_server::web::{self, WebSettings};
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::controller_setup::load_config;
use crate::timing::{bus_timing_json, print_timing};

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

fn arm_setup<P: Plant>(
    name: &str,
    config: ControllerConfig,
    plant: P,
    control: &Arc<Lease>,
) -> (ArmSetup<P>, Link) {
    let (link, endpoint) = Link::for_controller(&config, Arc::clone(control));
    (
        ArmSetup::new(name.to_owned(), config, plant, endpoint),
        link,
    )
}

fn simulator_setups(
    arms: &[ConfiguredArm],
    directory: &Path,
    should_stop: impl Fn() -> bool,
    control: &Arc<Lease>,
) -> anyhow::Result<Vec<(ArmSetup<SocketPlant>, Link)>> {
    // INVARIANT: Every arm's plant socket exists before the first accept, so a
    // simulator serving several arms can connect to all of them at once.
    let mut listeners = Vec::new();
    for arm in arms {
        let name = arm.name.as_str();
        let config = arm.config.clone();
        let plant_path = directory.join(format!("{name}.plant.sock"));
        let _ = std::fs::remove_file(&plant_path);
        let listener = UnixListener::bind(&plant_path)
            .with_context(|| format!("Cannot listen on {}", plant_path.display()))?;
        listeners.push((name, config, listener));
    }
    let mut setups = Vec::new();
    for (name, config, listener) in listeners {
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
        setups.push(arm_setup(name, config, plant, control));
    }
    Ok(setups)
}

fn hardware_setups(
    arms: &[ConfiguredArm],
    control: &Arc<Lease>,
) -> anyhow::Result<Vec<(ArmSetup<HardwarePlant>, Link)>> {
    let mut setups = Vec::new();
    for arm in arms {
        let name = arm.name.as_str();
        let config = arm.config.clone();
        let plant = open_hardware_plant(&config, &arm.config_path)
            .with_context(|| format!("Arm {name}'s hardware"))?;
        setups.push(arm_setup(name, config, plant, control));
    }
    Ok(setups)
}

fn no_physics_setups(
    arms: &[ConfiguredArm],
    plant_lag_seconds: f64,
    control: &Arc<Lease>,
) -> Vec<(ArmSetup<NoPhysicsStandIn>, Link)> {
    let mut setups = Vec::new();
    for arm in arms {
        let name = arm.name.as_str();
        let config = arm.config.clone();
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
        setups.push(arm_setup(name, config, plant, control));
    }
    setups
}

fn validate_arms(arms: &[ConfiguredArm]) -> anyhow::Result<()> {
    ensure!(!arms.is_empty(), "At least one arm is required");
    hebbian_rua_core::profile::validate_arm_names(arms.iter().map(|arm| arm.name.as_str()))
}

pub(crate) enum ControllerDeployment {
    Local(PlantSelection),
    Remote(controller_supervisor::RemoteControllerListener),
}

impl ControllerDeployment {
    fn start(
        self,
        arms: Vec<(String, PathBuf)>,
        session: hebbian_rua_core::controller_bridge::ServerSession,
        links: BTreeMap<String, Arc<Link>>,
        lease: Arc<Lease>,
        shutdown: Arc<AtomicBool>,
    ) -> anyhow::Result<(
        controller_supervisor::ControllerSupervisor,
        std::thread::JoinHandle<()>,
    )> {
        match self {
            Self::Local(plant) => Ok(controller_supervisor::start(
                ControllerLaunch {
                    executable: hebbian_rua_core::running_executable_for_child()?,
                    arms,
                    plant,
                },
                session,
                links,
                lease,
                shutdown,
            )),
            Self::Remote(configuration) => {
                controller_supervisor::start_remote(configuration, session, links, lease, shutdown)
            }
        }
    }
}

pub(crate) fn run_supervised(
    arms: &[ConfiguredArm],
    controller: ControllerDeployment,
    http_address: &str,
    (web, capabilities): (WebSettings, web::MediaCapabilities),
    media: &crate::media::MediaPlan,
) -> anyhow::Result<()> {
    validate_arms(arms)?;
    let shutdown_requested = shutdown_flag()?;
    let lease = Arc::new(Lease::new(LEASE));
    let mut links = BTreeMap::new();
    let mut handoffs = BTreeMap::new();
    let mut controller_arms = Vec::new();
    for arm in arms {
        let (link, handoff) = Link::for_server(&arm.config, Arc::clone(&lease))?;
        let link = Arc::new(link);
        handoffs.insert(arm.name.as_str().to_owned(), handoff);
        links.insert(arm.name.as_str().to_owned(), link);
        controller_arms.push((arm.name.as_str().to_owned(), arm.config_path.clone()));
    }
    let session = hebbian_rua_core::controller_bridge::ServerSession::new(handoffs);
    let (supervisor, supervisor_thread) = controller.start(
        controller_arms,
        session,
        links.clone(),
        lease,
        Arc::clone(&shutdown_requested),
    )?;
    let directories = server_api::controller_trace_directories(
        arms.iter().map(|arm| (arm.name.as_str(), &arm.config)),
    );
    let mut mounted = None;
    let media_status = web.media_status.clone();
    let remote_cameras = capabilities.remote_cameras();
    let history_path = web.recordings_directory.join("history.sqlite3");
    let live_run = Arc::new(LiveRunStore::default());
    let server = HttpServer::start(
        http_address,
        directories,
        live_run.clone(),
        Arc::clone(&shutdown_requested),
        |runtime, bound| {
            let (routes, mounted_routes) = web::mount(
                runtime,
                bound,
                web,
                capabilities,
                supervisor.availability_reader(),
            );
            supervisor.attach_recording(mounted_routes.recording.clone());
            mounted = Some(mounted_routes);
            Ok(routes
                .merge(run_telemetry::routes(live_run))
                .merge(controller_supervisor::router(supervisor)))
        },
    );
    let (server, mounted) = match server.and_then(|server| {
        let mounted = mounted.context("The server routes were not mounted")?;
        let recording = mounted.recording.clone();
        server.attach_job_history(&history_path, move || recording.active_recording())?;
        Ok((server, mounted))
    }) {
        Ok(started) => started,
        Err(error) => {
            shutdown_requested.store(true, Ordering::Release);
            let _ = supervisor_thread.join();
            return Err(error);
        }
    };
    let handles = links
        .iter()
        .map(|(name, link)| (name.clone(), link.handle()))
        .collect();
    mounted.attach_job_cameras(&server);
    mounted.attach_arms(&server.runtime_handle(), &handles);
    server.attach_arms(handles);
    let runtime = server.runtime_handle();
    let media = crate::media::MediaSupervisor::start(
        &runtime,
        media,
        &web::local_http_url(server.local_address()),
        &media_status,
        remote_cameras,
    );
    // CONSTRAINT: Launchers read the bound address from this startup announcement.
    eprintln!("HTTP on http://{}", server.local_address());
    while !shutdown_requested.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = supervisor_thread.join();
    runtime.block_on(async {
        mounted.recording.shutdown().await;
        media.shutdown().await;
    });
    server.close();
    for link in links.into_values() {
        if let Ok(link) = Arc::try_unwrap(link) {
            link.close();
        }
    }
    Ok(())
}

struct ControllerTarget {
    endpoint: tonic::transport::Endpoint,
    credential: String,
    instance: ControllerInstanceId,
}

impl ControllerTarget {
    fn parse(endpoint: &str, instance: uuid::Uuid) -> anyhow::Result<Self> {
        use tonic::transport::{ClientTlsConfig, Endpoint};

        let endpoint = Endpoint::from_shared(endpoint.to_owned())?;
        let endpoint = match endpoint.uri().scheme_str() {
            Some("https") => endpoint.tls_config(ClientTlsConfig::new().with_native_roots())?,
            Some("http")
                if endpoint
                    .uri()
                    .host()
                    .and_then(|host| host.parse::<std::net::IpAddr>().ok())
                    .is_some_and(|address| address.is_loopback()) =>
            {
                endpoint
            }
            _ => anyhow::bail!("Controller endpoint must use HTTPS or a loopback IP"),
        };
        let credential =
            std::env::var("RUA_CONTROLLER_CREDENTIAL").context("Missing controller credential")?;
        ensure!(!credential.is_empty(), "Empty controller credential");
        Ok(Self {
            endpoint,
            credential,
            instance: ControllerInstanceId(*instance.as_bytes()),
        })
    }
}

fn run_connected<P: Plant>(
    setups: &mut [ArmSetup<P>],
    links: &[Link],
    target: &ControllerTarget,
    shutdown_requested: &Arc<AtomicBool>,
    verify_torque: bool,
) -> anyhow::Result<Vec<(String, Report)>> {
    for setup in setups.iter_mut() {
        setup.verify_disabled(verify_torque)?;
    }
    let arms: BTreeMap<String, LinkHandle> = setups
        .iter()
        .zip(links)
        .map(|(setup, link)| (setup.name.clone(), link.handle()))
        .collect();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let instance = target.instance;
    let socket = runtime.block_on(connect_controller(
        target.endpoint.clone(),
        &target.credential,
        instance,
        arms.keys().cloned().collect(),
    ))?;
    let stop_socket = socket.duplicate()?;
    let shutting_down = Arc::new(AtomicBool::new(false));
    let service_shutting_down = Arc::clone(&shutting_down);
    let service_shutdown_requested = Arc::clone(shutdown_requested);
    let service = std::thread::spawn(move || {
        let result = hebbian_rua_core::controller_service::serve_controller(
            socket,
            instance,
            &arms,
            &service_shutdown_requested,
        );
        if !service_shutting_down.load(Ordering::Acquire)
            && !service_shutdown_requested.load(Ordering::Acquire)
        {
            tracing::error!(?result, "Server connection lost");
            // INVARIANT: The guard, when present, takes over after the controller exits.
            // Do not run the normal return-to-rest shutdown without the server.
            std::process::exit(1);
        }
    });
    let reports = run_arms(setups, None, shutdown_requested);
    shutting_down.store(true, Ordering::Release);
    let _ = stop_socket.close();
    let _ = service.join();
    Ok(reports)
}

fn run_setups<P: Plant>(
    setups_and_links: Vec<(ArmSetup<P>, Link)>,
    target: &ControllerTarget,
    shutdown_requested: &Arc<AtomicBool>,
    hardware: bool,
    trajectory_tracking: TrajectoryTracking,
    bus_timing: impl Fn(&P) -> Option<serde_json::Value>,
) -> anyhow::Result<()> {
    let (mut setups, links): (Vec<_>, Vec<_>) = setups_and_links
        .into_iter()
        .map(|(setup, link)| (setup.with_trajectory_tracking(trajectory_tracking), link))
        .unzip();
    let reports = run_connected(&mut setups, &links, target, shutdown_requested, hardware)?;
    for ((setup, link), (name, report)) in setups.into_iter().zip(links).zip(&reports) {
        print_timing(name, report, bus_timing(setup.plant()));
        link.close();
    }
    Ok(())
}

fn select_plant(
    arms: &[ConfiguredArm],
    socket_directory: Option<PathBuf>,
    plant_lag_seconds: f64,
    hardware: bool,
) -> anyhow::Result<PlantSelection> {
    ensure!(
        plant_lag_seconds.is_finite() && plant_lag_seconds > 0.0,
        "--plant-lag-seconds must be positive"
    );
    let uses_simulator = |arm: &ConfiguredArm| arm.config.simulator_timeouts().is_some();
    if arms.iter().any(uses_simulator) {
        ensure!(
            !hardware && arms.iter().all(uses_simulator),
            "Arms with a sim_plant section cannot share a controller with arms on other plants"
        );
        Ok(PlantSelection::Simulator {
            socket_directory: socket_directory
                .context("Arms on a simulator need --socket-directory for their plant sockets")?,
        })
    } else if hardware {
        for arm in arms {
            validate_hardware_config(&arm.config).with_context(|| format!("Arm {:?}", arm.name))?;
        }
        Ok(PlantSelection::Servos)
    } else {
        Ok(PlantSelection::NoPhysicsStandIn {
            lag_seconds: plant_lag_seconds,
        })
    }
}

fn trajectory_tracking_for(plant: &PlantSelection) -> TrajectoryTracking {
    match plant {
        PlantSelection::Servos => TrajectoryTracking::SlowOnLag,
        PlantSelection::Simulator { .. } | PlantSelection::NoPhysicsStandIn { .. } => {
            TrajectoryTracking::Unadjusted
        }
    }
}

pub(crate) fn run_configured(
    arms: &[ConfiguredArm],
    server_endpoint: &str,
    server_pid: Option<u32>,
    instance: Option<uuid::Uuid>,
    socket_directory: Option<PathBuf>,
    plant_lag_seconds: f64,
    hardware: bool,
) -> anyhow::Result<()> {
    validate_arms(arms)?;
    let target =
        ControllerTarget::parse(server_endpoint, instance.unwrap_or_else(uuid::Uuid::new_v4))?;
    let plant = select_plant(arms, socket_directory, plant_lag_seconds, hardware)?;
    let shutdown_requested = shutdown_flag()?;
    let control = Arc::new(Lease::new(LEASE));
    let trajectory_tracking = trajectory_tracking_for(&plant);
    match plant {
        PlantSelection::Servos => run_setups(
            hardware_setups(arms, &control)?,
            &target,
            &shutdown_requested,
            true,
            trajectory_tracking,
            |plant| Some(bus_timing_json(hardware_bus_timing(plant))),
        ),
        PlantSelection::Simulator { socket_directory } => run_setups(
            simulator_setups(
                arms,
                &socket_directory,
                || {
                    shutdown_requested.load(Ordering::Acquire)
                        || server_pid.is_some_and(|pid| std::os::unix::process::parent_id() != pid)
                },
                &control,
            )?,
            &target,
            &shutdown_requested,
            false,
            trajectory_tracking,
            |_| None,
        ),
        PlantSelection::NoPhysicsStandIn { lag_seconds } => run_setups(
            no_physics_setups(arms, lag_seconds, &control),
            &target,
            &shutdown_requested,
            false,
            trajectory_tracking,
            |_| None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_slows_trajectory_progress_for_so101_hardware_only() {
        assert_eq!(
            trajectory_tracking_for(&PlantSelection::Servos),
            TrajectoryTracking::SlowOnLag
        );
        assert_eq!(
            trajectory_tracking_for(&PlantSelection::Simulator {
                socket_directory: PathBuf::from("simulator"),
            }),
            TrajectoryTracking::Unadjusted
        );
        assert_eq!(
            trajectory_tracking_for(&PlantSelection::NoPhysicsStandIn { lag_seconds: 0.05 }),
            TrajectoryTracking::Unadjusted
        );
    }
}
