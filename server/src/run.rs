use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use axum::{
    Json,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use hebbian_contracts::{ConfigurationRevision, ControllerDescriptor, GroupConfiguration};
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

use crate::controller_setup::ConfiguredArm;

mod controller;
mod groups;
mod management;

pub(crate) use controller::run_controller;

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
        arms: Vec<(String, PathBuf)>,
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

#[derive(Clone)]
pub(crate) struct ControllerGroup {
    pub name: String,
    pub arms: Vec<ConfiguredArm>,
    pub deployment: ControllerDeployment,
}

fn start_controller_groups(
    groups: Vec<ControllerGroup>,
    archive: Option<&recordings::RecordingArchive>,
    shutdown: &Arc<AtomicBool>,
    parked: bool,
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
        if parked {
            running.supervisors.insert(
                group.name,
                controller_supervisor::ControllerSupervisor::parked(),
            );
            continue;
        }
        let name: Arc<str> = Arc::from(group.name.as_str());
        let mut links = BTreeMap::new();
        let mut handoffs = BTreeMap::new();
        let mut assignments = Vec::new();
        if let ControllerDeployment::Remote(configuration) = &mut group.deployment {
            configuration.activation = activation.cloned();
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
    pub(crate) activation_directory: Option<Arc<tempfile::TempDir>>,
    pub group_scope: Option<String>,
    pub groups: Vec<ControllerGroup>,
    pub web: WebSettings,
    pub media: crate::media::MediaPlan,
}

pub(crate) trait Management: Send + Sync {
    fn initial(&self, group: &str) -> anyhow::Result<ConfigurationRevision>;
    fn read(&self, group: &str) -> anyhow::Result<ConfigurationRevision>;
    fn provisioned_arms(&self, group: &str) -> Vec<String>;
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
}

struct RunningApi {
    topology: Vec<ControllerDescriptor>,
    prefix: Option<String>,
    trace_directories: Vec<PathBuf>,
    controllers: ControllerGroups,
    web: WebSettings,
    media: crate::media::MediaPlan,
    // INVARIANT: The controller can reread its launch files on restart. Drop
    // them only after the supervisors and their children have shut down.
    _activation_directory: Option<Arc<tempfile::TempDir>>,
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
    fn start(
        mut deployment: ApiDeployment,
        parked: bool,
        activation: Option<&ControllerActivation>,
    ) -> anyhow::Result<Self> {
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
                    .filter(|_| !parked)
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
                &Arc::new(AtomicBool::new(false)),
                parked,
                activation,
            )?,
            web: deployment.web,
            media: deployment.media,
            _activation_directory: deployment.activation_directory,
        })
    }

    fn url(&self, bound: std::net::SocketAddr) -> String {
        format!(
            "{}{}",
            web::local_http_url(bound),
            self.prefix.as_deref().unwrap_or("")
        )
    }

    fn attach_history(
        &self,
        runtime: &tokio::runtime::Handle,
        job_runtime: &JobRuntime,
        mounted: &web::Mounted,
    ) -> anyhow::Result<()> {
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
            job_runtime.attach_postgres_job_history(
                &database_url,
                Arc::from(format!("{namespace}{group}")),
                active_recording,
            )?;
        } else {
            job_runtime.attach_job_history(
                &self.web.recordings_directory.join("history.sqlite3"),
                active_recording,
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
        mounted.attach_arms(&handles);
        job_runtime.attach_arms(handles, Arc::clone(&self.controllers.motion_authority));
    }

    fn mount(
        &self,
        runtime: &tokio::runtime::Handle,
        address: std::net::SocketAddr,
        capabilities: web::MediaCapabilities,
        assignment: Option<&AssignmentCheck>,
    ) -> anyhow::Result<(axum::Router, web::Mounted, Arc<JobRuntime>)> {
        let live_run = Arc::new(LiveRunStore::default());
        let job_runtime = JobRuntime::new(runtime, Arc::clone(&self.controllers.shutdown));
        let scope = HttpScope::from_runtime(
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
        let (routes, mounted) = web::mount_at_url(
            runtime,
            self.url(address),
            self.web.clone(),
            capabilities,
            assignment.cloned(),
            move || availability.iter().all(|available| available()),
        );
        self.attach_history(runtime, &job_runtime, &mounted)?;
        let recording = mounted.recording.clone();
        scope.attach_agent_task_observer(move |task_id, activity| {
            let recording = recording.clone();
            async move { recording.agent_task_activity(&task_id, activity).await }
        });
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
    // INVARIANT: Historical data spans the full provisioned set even when only
    // a subset is running. Bind the gateway grant to that complete inventory.
    let expected_memberships = request.headers().get_all("x-rua-expected-controller-arms");
    let mut expected_memberships = expected_memberships.iter();
    let controller_arms = match &membership {
        ControllerMembership::Optional(arms) | ControllerMembership::Required(arms) => arms,
    };
    let matches_membership = match expected_memberships.next() {
        None => matches!(membership, ControllerMembership::Optional(_)),
        Some(expected) => {
            expected_memberships.next().is_none()
                && serde_json::from_slice::<Vec<String>>(expected.as_bytes()).is_ok_and(|arms| {
                    arms.len() == controller_arms.len()
                        && arms.into_iter().collect::<BTreeSet<_>>() == **controller_arms
                })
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
    management: Option<Arc<dyn Management>>,
) -> anyhow::Result<()> {
    let require_gateway_membership = match std::env::var("RUA_REQUIRE_CONTROLLER_MEMBERSHIP") {
        Ok(value) => value
            .parse::<bool>()
            .context("RUA_REQUIRE_CONTROLLER_MEMBERSHIP must be true or false")?,
        Err(std::env::VarError::NotPresent) => false,
        Err(error) => return Err(error).context("Read RUA_REQUIRE_CONTROLLER_MEMBERSHIP"),
    };
    let shutdown_requested = shutdown_flag()?;
    let stopping = Arc::clone(&shutdown_requested);
    let (server, groups) = HttpListener::start(http_address, move |runtime, bound| {
        groups::mount(
            deployments,
            runtime,
            bound,
            capabilities,
            management.as_ref(),
            require_gateway_membership,
            &stopping,
        )
    })?;
    // CONSTRAINT: Launchers read the bound address from this startup announcement.
    eprintln!("HTTP on http://{}", server.local_address());
    while !shutdown_requested.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(50));
    }
    for group in &groups {
        group.begin_shutdown();
    }
    for group in groups {
        group.shutdown();
    }
    server.close();
    Ok(())
}
