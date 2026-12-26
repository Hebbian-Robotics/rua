use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use hebbian_contracts::{ConfigurationRevision, GroupConfiguration};
use hebbian_rua_controller::control_link::Link;
use hebbian_rua_controller::motion_authority::MotionAuthority;
use hebbian_rua_core::runtime::{AssignmentCheck, JobRuntime};
use hebbian_rua_core::server_api::{self, HttpListener, HttpScope};
use hebbian_rua_server::controller_grpc::ControllerActivation;
use hebbian_rua_server::controller_process::{ControllerLaunch, PlantSelection};
use hebbian_rua_server::controller_supervisor;
use hebbian_rua_server::run_telemetry::{self, LiveRunStore};
use hebbian_rua_server::web::{self, WebSettings};
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::controller_setup::ConfiguredControlGroup;

mod controller;
mod fleet;
mod groups;
mod management;
mod trace_archives;

pub(crate) use controller::run_controller;
pub(crate) use controller::{MOTOR_PROTOCOL, run_motor_runtime};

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

#[derive(Clone)]
pub(crate) enum ControllerDeployment {
    Local(PlantSelection),
    Remote(Box<controller_supervisor::RemoteControllerListener>),
}

impl ControllerDeployment {
    fn start(
        self,
        group: Arc<str>,
        control_groups: Vec<(String, PathBuf)>,
        session: hebbian_rua_controller::controller_bridge::ServerSession,
        links: BTreeMap<String, Arc<Link>>,
        motion_authority: Arc<MotionAuthority>,
        shutdown: Arc<AtomicBool>,
    ) -> anyhow::Result<(
        controller_supervisor::ControllerSupervisor,
        controller_supervisor::ControllerWorker,
    )> {
        match self {
            Self::Local(plant) => Ok(controller_supervisor::start(
                group,
                ControllerLaunch {
                    executable: hebbian_rua_controller::running_executable_for_child()?,
                    control_groups,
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
                control_groups,
                session,
                links,
                motion_authority,
                shutdown,
            ),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ControllerGroup {
    pub name: String,
    pub control_groups: Vec<ConfiguredControlGroup>,
    pub deployment: ControllerDeployment,
}

impl ControllerGroup {
    pub(crate) fn runs_simulator(&self) -> bool {
        matches!(
            self.deployment,
            ControllerDeployment::Local(PlantSelection::Simulator { .. })
        )
    }
}

fn start_controller_groups(
    groups: Vec<ControllerGroup>,
    archive: Option<&recordings::RecordingArchive>,
    shutdown: &Arc<AtomicBool>,
    activation: Option<&ControllerActivation>,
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
            configuration.activation = activation.cloned();
            configuration.trace_archive = archive.map(recordings::RecordingArchive::traces);
            configuration.trace_directories = group
                .control_groups
                .iter()
                .map(|control_group| {
                    let name = control_group.name.as_str();
                    (
                        name.to_owned(),
                        control_group
                            .config
                            .control_group_trace_directory(name, group.control_groups.len()),
                    )
                })
                .collect();
        }
        for control_group in group.control_groups {
            let control_group_name = control_group.name.as_str().to_owned();
            let plant_access = match &group.deployment {
                ControllerDeployment::Local(
                    PlantSelection::NoPhysicsStandIn { .. } | PlantSelection::Simulator { .. },
                ) => hebbian_rua_controller::control_link::PlantAccess::Commandable,
                ControllerDeployment::Local(PlantSelection::ConfiguredHardware)
                | ControllerDeployment::Remote(_) => {
                    crate::controller_backend::plant_access(&control_group.config)
                }
            };
            let (link, handoff) = Link::for_server_group(
                &control_group.config,
                Arc::clone(&motion_authority),
                Arc::clone(&name),
                plant_access,
            )?;
            let link = Arc::new(link);
            handoffs.insert(control_group_name.clone(), handoff);
            links.insert(control_group_name.clone(), Arc::clone(&link));
            running.links.insert(control_group_name.clone(), link);
            assignments.push((control_group_name, control_group.config_path));
        }
        let session = hebbian_rua_controller::controller_bridge::ServerSession::new(handoffs);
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
    threads: Vec<controller_supervisor::ControllerWorker>,
    links: BTreeMap<String, Arc<Link>>,
    shutdown: Arc<AtomicBool>,
}

impl ControllerGroups {
    fn join(&mut self, replacing_until_shutdown: Option<&AtomicBool>) -> anyhow::Result<()> {
        self.shutdown.store(true, Ordering::Release);
        let mut result = Ok(());
        for thread in self.threads.drain(..) {
            result = result.and(thread.join(replacing_until_shutdown));
        }
        result
    }
}

impl Drop for ControllerGroups {
    fn drop(&mut self) {
        if let Err(error) = self.join(None) {
            tracing::error!(%error, "Controller shutdown failed");
        }
        for link in std::mem::take(&mut self.links).into_values() {
            if let Ok(link) = Arc::try_unwrap(link) {
                link.close();
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct ApiDeployment {
    // INVARIANT: The robot this deployment runs; None when nothing records robots.
    pub(crate) composition: Option<hebbian_contracts::Composition>,
    pub(crate) activation_directory: Option<Arc<tempfile::TempDir>>,
    // INVARIANT: Stable name for this robot's recordings, history and archived traces.
    pub storage_id: String,
    pub group: ControllerGroup,
    pub web: WebSettings,
    pub media: crate::media::MediaPlan,
}

// WHY: Controllers come from the configuration store, so the server starts and
// retires them while it runs. A managed and an unmanaged server differ only in
// where the records are and whether operators may edit them.
pub(crate) trait ControllerSource: Send + Sync {
    fn fleet(&self) -> anyhow::Result<hebbian_contracts::ControllerFleet>;
    // INVARIANT: Admitting prepares the controller's first deployment; nothing
    // runs until the fleet starts it. A failed admission leaves nothing behind.
    fn admit(
        &self,
        controller: &str,
        provisioning: &hebbian_contracts::ControllerProvisioning,
    ) -> anyhow::Result<Admission>;
    fn release(&self, controller: &str);
}

pub(crate) struct Admission {
    pub(crate) deployment: ApiDeployment,
    pub(crate) revision: Option<ConfigurationRevision>,
}

pub(crate) trait Management: Send + Sync {
    fn list_controllers(&self) -> anyhow::Result<hebbian_contracts::ControllerFleet>;
    fn read_controller(
        &self,
        controller: &hebbian_contracts::Identifier,
    ) -> anyhow::Result<Option<hebbian_contracts::ControllerProvisioningRevision>>;
    fn commit_controller(
        &self,
        controller: &hebbian_contracts::Identifier,
        expected: u64,
        provisioning: &hebbian_contracts::ControllerProvisioning,
        operator_proof: Option<&str>,
    ) -> anyhow::Result<hebbian_contracts::ControllerProvisioningRevision>;
    fn retire_controller(
        &self,
        controller: &hebbian_contracts::Identifier,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> anyhow::Result<hebbian_contracts::ControllerProvisioningRevision>;
    fn read(&self, group: &str) -> anyhow::Result<ConfigurationRevision>;
    fn provisioned_control_groups(&self, group: &str) -> Vec<String>;
    fn build(
        &self,
        group: &str,
        configuration: &GroupConfiguration,
        revision: u64,
    ) -> anyhow::Result<ApiDeployment>;
    fn commit(
        &self,
        group: &str,
        expected: u64,
        configuration: &GroupConfiguration,
        operator_proof: Option<&str>,
    ) -> anyhow::Result<ConfigurationRevision>;
    fn verify(
        &self,
        group: &str,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> anyhow::Result<ConfigurationRevision>;
    fn standalone_camera_access(
        &self,
        id: &hebbian_contracts::CameraId,
        name: &hebbian_contracts::CameraName,
        expected: Option<u64>,
    ) -> anyhow::Result<hebbian_contracts::RoomAccess>;
    fn list_cameras(&self) -> anyhow::Result<Vec<hebbian_contracts::CameraRevision>>;
    fn read_camera(
        &self,
        id: &hebbian_contracts::CameraId,
    ) -> anyhow::Result<hebbian_contracts::CameraRevision>;
    fn read_camera_revision(
        &self,
        id: &hebbian_contracts::CameraId,
        revision: u64,
    ) -> anyhow::Result<hebbian_contracts::CameraRevision>;
    fn commit_camera(
        &self,
        id: &hebbian_contracts::CameraId,
        expected: u64,
        camera: &hebbian_contracts::CameraRecord,
        operator_proof: Option<&str>,
    ) -> anyhow::Result<hebbian_contracts::CameraRevision>;
    fn record_robot(
        &self,
        group: &str,
        composition: &hebbian_contracts::Composition,
        adopt: Option<&hebbian_contracts::RobotId>,
    ) -> anyhow::Result<hebbian_contracts::RobotRecord>;
    fn read_robot(
        &self,
        id: &hebbian_contracts::RobotId,
    ) -> anyhow::Result<Option<hebbian_contracts::RobotRecord>>;
    fn list_robots(&self) -> anyhow::Result<Vec<hebbian_contracts::RobotRecord>>;
    fn record_correction(
        &self,
        request: hebbian_contracts::RobotCorrectionRequest,
    ) -> anyhow::Result<hebbian_contracts::RecordedRobotCorrection>;
    fn list_corrections(&self) -> anyhow::Result<Vec<hebbian_contracts::RecordedRobotCorrection>>;
}

// WHY: History is kept forever unless an operator chooses a retention period,
// so no deployment loses history it did not opt out of.
fn history_retention_days() -> anyhow::Result<Option<u32>> {
    match std::env::var("RUA_HISTORY_RETENTION_DAYS") {
        Ok(days) => {
            let days: u32 =
                days.parse().ok().filter(|days| *days > 0).context(
                    "RUA_HISTORY_RETENTION_DAYS must be a whole number of days above zero",
                )?;
            Ok(Some(days))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn spawn_history_retention(
    runtime: &tokio::runtime::Handle,
    job_runtime: std::sync::Weak<JobRuntime>,
    days: u32,
) {
    const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_hours(1);
    runtime.spawn(async move {
        let mut sweeps = tokio::time::interval(SWEEP_INTERVAL);
        loop {
            sweeps.tick().await;
            // INVARIANT: The sweep ends with the installation that started it.
            let Some(job_runtime) = job_runtime.upgrade() else {
                return;
            };
            let Some(history) = job_runtime.history().cloned() else {
                return;
            };
            let instance = job_runtime.instance_id().to_owned();
            drop(job_runtime);
            let retained = std::time::Duration::from_hours(u64::from(days) * 24);
            let cutoff = hebbian_contracts::UnixNanos(
                hebbian_contracts::UnixNanos::now()
                    .0
                    .saturating_sub(u64::try_from(retained.as_nanos()).unwrap_or(u64::MAX)),
            );
            match history.forget_before(cutoff, instance).await {
                Ok(0) => {}
                Ok(forgotten) => tracing::info!(forgotten, days, "Forgot history past retention"),
                Err(error) => tracing::warn!(%error, "Could not apply history retention"),
            }
        }
    });
}

// WHY: Runs and agent events are tagged with the robot the controller is when
// they are recorded, which changes whenever its composition does.
type CurrentRobot = Arc<dyn Fn() -> Option<hebbian_contracts::RobotId> + Send + Sync>;

type CurrentSession = Arc<dyn Fn() -> Option<hebbian_contracts::SessionId> + Send + Sync>;

#[derive(Clone)]
struct ServerHistory {
    pool: hebbian_rua_core::runtime::PostgresHistoryPool,
    namespace: String,
}

impl ServerHistory {
    fn from_environment(runtime: &tokio::runtime::Handle) -> anyhow::Result<Option<Self>> {
        let Some(database_url) = std::env::var_os("RUA_HISTORY_DATABASE_URL") else {
            return Ok(None);
        };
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
        let _runtime = runtime.enter();
        Ok(Some(Self {
            pool: hebbian_rua_core::runtime::PostgresHistoryPool::new(&database_url)?,
            namespace,
        }))
    }
}

struct RunningApi {
    history: Option<ServerHistory>,
    storage_id: String,
    trace_directories: Vec<PathBuf>,
    controllers: ControllerGroups,
    web: WebSettings,
    media: crate::media::MediaPlan,
    // INVARIANT: The controller can reread its launch files on restart. Drop
    // them only after the supervisors and their children have shut down.
    _activation_directory: Option<Arc<tempfile::TempDir>>,
}

impl RunningApi {
    fn start(
        mut deployment: ApiDeployment,
        history: Option<ServerHistory>,
        activation: Option<&ControllerActivation>,
        archive: Option<&crate::RecordingArchiveFactory>,
    ) -> anyhow::Result<Self> {
        deployment.web.recording_archive = archive
            .map(|open| open(&deployment.storage_id))
            .transpose()?;
        let group = &deployment.group;
        let trace_directories = server_api::controller_trace_directories(
            group
                .control_groups
                .iter()
                .map(|control_group| (control_group.name.as_str(), &control_group.config)),
        );
        Ok(Self {
            history,
            storage_id: deployment.storage_id,
            trace_directories: server_api::trace_directories(
                trace_directories.iter().map(PathBuf::as_path),
            ),
            controllers: start_controller_groups(
                vec![deployment.group],
                deployment.web.recording_archive.as_ref(),
                &Arc::new(AtomicBool::new(false)),
                activation,
            )?,
            web: deployment.web,
            media: deployment.media,
            _activation_directory: deployment.activation_directory,
        })
    }

    fn attach_history(
        &self,
        job_runtime: &JobRuntime,
        mounted: &web::Mounted,
        current_robot: CurrentRobot,
        current_session: CurrentSession,
    ) -> anyhow::Result<()> {
        let recording = mounted.recording.clone();
        let sources = || hebbian_rua_core::runtime::HistorySources {
            active_recording: Arc::new(move || recording.active_recording()),
            current_robot,
            current_session,
        };
        if let Some(history) = &self.history {
            let group = format!("{}/groups/{}", history.namespace, self.storage_id);
            job_runtime.attach_postgres_job_history(&history.pool, Arc::from(group), sources())?;
        } else {
            job_runtime.attach_job_history(
                &self.web.recordings_directory.join("history.sqlite3"),
                sources(),
            )?;
        }
        Ok(())
    }

    fn attach_controllers(
        &self,
        job_runtime: &JobRuntime,
        mounted: &web::Mounted,
        assignment: Option<&AssignmentCheck>,
    ) {
        for supervisor in self.controllers.supervisors.values() {
            supervisor.attach_recording(&mounted.recording);
            if let Some(check) = assignment {
                supervisor.attach_assignment(Arc::clone(check));
            }
        }
        let handles = self
            .controllers
            .links
            .iter()
            .map(|(name, link)| (name.clone(), link.handle()))
            .collect();
        mounted.attach_job_cameras(job_runtime);
        mounted.attach_control_groups(&handles);
        job_runtime.attach_control_groups(handles, Arc::clone(&self.controllers.motion_authority));
    }

    fn mount(
        &self,
        runtime: &tokio::runtime::Handle,
        telemetry: web::TelemetrySource,
        capabilities: web::MediaCapabilities,
        assignment: Option<&AssignmentCheck>,
        current_robot: CurrentRobot,
        current_session: CurrentSession,
    ) -> anyhow::Result<(axum::Router, web::Mounted, Arc<JobRuntime>)> {
        let live_run = Arc::new(LiveRunStore::default());
        let job_runtime = JobRuntime::new(runtime, Arc::clone(&self.controllers.shutdown));
        let scope = HttpScope::new(
            Arc::clone(&job_runtime),
            self.trace_directories.clone(),
            live_run.clone(),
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
        let (routes, mounted) = web::mount_with_telemetry(
            runtime,
            telemetry,
            self.web.clone(),
            capabilities,
            assignment.cloned(),
            move || availability.iter().all(|available| available()),
        );
        self.attach_history(&job_runtime, &mounted, current_robot, current_session)?;
        if let Some(days) = history_retention_days()? {
            spawn_history_retention(runtime, Arc::downgrade(&job_runtime), days);
        }
        self.attach_controllers(&job_runtime, &mounted, assignment);
        let routes = scope
            .routes()
            .merge(routes)
            .merge(run_telemetry::routes(live_run))
            .merge(controller_supervisor::group_router(
                self.controllers.supervisors.clone(),
            ));
        Ok((routes, mounted, job_runtime))
    }
}

pub(crate) fn run_supervised(
    source: Arc<dyn ControllerSource>,
    http_address: &str,
    capabilities: &web::MediaCapabilities,
    management: Option<Arc<dyn Management>>,
    extensions: crate::ServerExtensions,
) -> anyhow::Result<()> {
    // WHY: A gateway that states each controller's provisioned control groups can require it
    // on operator routes, so a stale fleet record cannot configure the wrong robot.
    let require_controller_membership = match std::env::var("RUA_REQUIRE_CONTROLLER_MEMBERSHIP") {
        Ok(value) => value
            .parse::<bool>()
            .context("RUA_REQUIRE_CONTROLLER_MEMBERSHIP must be true or false")?,
        Err(std::env::VarError::NotPresent) => false,
        Err(error) => return Err(error).context("Read RUA_REQUIRE_CONTROLLER_MEMBERSHIP"),
    };
    let shutdown_requested = shutdown_flag()?;
    let crate::ServerExtensions {
        workspace_catalog,
        workspace_identity,
        recording_archive,
    } = extensions;
    let archive_routes = management
        .as_ref()
        .map(|_| trace_archives::trace_archive_routes(recording_archive.clone()))
        .transpose()?;
    let status = Arc::new(fleet::FleetStatus::default());
    let provisioning_routes = management
        .as_ref()
        .map(|store| management::controllers::routes(store, Arc::clone(&status)))
        .transpose()?;
    let (server, controllers) = HttpListener::start(http_address, move |runtime, bound| {
        let (routes, controllers) = groups::mount(
            runtime,
            bound,
            capabilities,
            management.as_ref(),
            groups::MountOptions {
                require_controller_membership,
                workspace_catalog,
                workspace_identity,
                recording_archive,
            },
        )?;
        Ok((
            routes
                .merge(archive_routes.unwrap_or_default())
                .merge(provisioning_routes.unwrap_or_default()),
            controllers,
        ))
    })?;
    let mut reconciler = fleet::Reconciler::new(source, Arc::clone(&controllers), status);
    reconciler.step();
    // CONSTRAINT: Launchers read the bound address from this startup announcement.
    eprintln!("HTTP on http://{}", server.local_address());
    let mut next_poll = std::time::Instant::now() + fleet::POLL_INTERVAL;
    while !shutdown_requested.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(50));
        if std::time::Instant::now() >= next_poll {
            reconciler.step();
            next_poll = std::time::Instant::now() + fleet::POLL_INTERVAL;
        }
    }
    controllers.shutdown();
    server.close();
    Ok(())
}
