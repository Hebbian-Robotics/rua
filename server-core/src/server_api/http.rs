use hebbian_contracts::{LeasedStopOutcome, ServerMessage, TraceFile};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Context;
use async_compression::tokio::bufread::GzipEncoder;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::BufReader;
use tokio::sync::oneshot;
use tokio_util::io::ReaderStream;

use crate::control_link::LinkHandle;

use super::admission::AdmissionClosed;
use super::command_service::{
    self, CancellationFailure, SubmissionFailure, lease_refusal, lease_unavailable,
};
use super::http_state::{CameraInventorySource, ServerHttpState, SnapshotSubscription};
use super::submissions::{
    OperationId, RequestReservation, SubmissionCompletion, TerminalMotion, wait_for_outcome,
};
use super::{SHUTTING_DOWN, parse_operation_id};

const WORKER_THREADS: usize = 2;
const PREVIEW_WORKERS: usize = 4;
const OPERATION_WAIT: Duration = Duration::from_secs(20);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Serialize)]
struct Health {
    status: &'static str,
}

pub struct HttpScope {
    server_state: Arc<ServerHttpState>,
    runtime: tokio::runtime::Handle,
}

impl HttpScope {
    #[must_use]
    pub fn new(
        runtime: &tokio::runtime::Handle,
        trace_directories: Vec<PathBuf>,
        telemetry: Arc<dyn crate::server_api::telemetry::RunTelemetry>,
        shutdown_requested: Arc<AtomicBool>,
    ) -> Self {
        Self {
            server_state: Arc::new(ServerHttpState::new(
                runtime,
                shutdown_requested,
                trace_directories,
                telemetry,
            )),
            runtime: runtime.clone(),
        }
    }

    pub fn routes(&self) -> Router {
        router(Arc::clone(&self.server_state))
    }

    pub fn attach_trace_archive(&self, archive: recordings::TraceArchive) {
        let _ = self.server_state.trace_archive.set(archive);
    }

    pub fn attach_job_cameras(&self, source: super::JobCameraSource) {
        self.server_state.jobs.attach_cameras(source);
    }

    pub fn attach_camera_inventory(&self, source: CameraInventorySource) {
        let _ = self.server_state.camera_inventory.set(source);
    }

    // INVARIANT: Attach before installing arms, so motion cannot begin without its history.
    pub fn attach_job_history(
        &self,
        path: &Path,
        active_recording: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> anyhow::Result<()> {
        self.server_state
            .job_history
            .set(super::job_history::JobHistory::open(
                path,
                active_recording,
            )?)
            .map_err(|_| anyhow::anyhow!("Job history is already attached"))
    }

    pub fn attach_postgres_job_history(
        &self,
        database_url: &str,
        group: Arc<str>,
        active_recording: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> anyhow::Result<()> {
        self.server_state
            .job_history
            .set(super::job_history::JobHistory::open_postgres(
                database_url,
                group,
                active_recording,
            )?)
            .map_err(|_| anyhow::anyhow!("Job history is already attached"))
    }

    pub fn attach_arms(&self, arms: BTreeMap<String, LinkHandle>) {
        self.server_state.attach_arms(arms, Some(&self.runtime));
    }
}

pub struct HttpServer {
    scope: HttpScope,
    listener: HttpListener,
}

impl HttpServer {
    // CONSTRAINT: Extra HTTP routes run outside the motor loop and must never make the control path wait on network I/O.
    pub fn start(
        address: &str,
        trace_directories: Vec<PathBuf>,
        telemetry: Arc<dyn crate::server_api::telemetry::RunTelemetry>,
        shutdown_requested: Arc<AtomicBool>,
        extra_routes: impl FnOnce(&tokio::runtime::Handle, SocketAddr) -> anyhow::Result<Router>,
    ) -> anyhow::Result<Self> {
        let (listener, scope) = HttpListener::start(address, |runtime, bound| {
            let scope = HttpScope::new(runtime, trace_directories, telemetry, shutdown_requested);
            let router = scope.routes().merge(extra_routes(runtime, bound)?);
            Ok((router, scope))
        })?;
        Ok(Self { scope, listener })
    }

    #[must_use]
    pub fn local_address(&self) -> SocketAddr {
        self.listener.local_address()
    }

    #[must_use]
    pub fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.listener.runtime_handle()
    }

    #[must_use]
    pub fn scope(&self) -> &HttpScope {
        &self.scope
    }

    pub fn attach_job_cameras(&self, source: super::JobCameraSource) {
        self.scope.attach_job_cameras(source);
    }

    pub fn attach_camera_inventory(&self, source: CameraInventorySource) {
        self.scope.attach_camera_inventory(source);
    }

    pub fn attach_job_history(
        &self,
        path: &Path,
        active_recording: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> anyhow::Result<()> {
        self.scope.attach_job_history(path, active_recording)
    }

    pub fn attach_arms(&self, arms: BTreeMap<String, LinkHandle>) {
        self.scope.attach_arms(arms);
    }

    pub fn close(self) {
        self.listener.close();
    }
}

pub struct HttpListener {
    runtime: Option<tokio::runtime::Runtime>,
    shutdown: Option<oneshot::Sender<()>>,
    address: SocketAddr,
}

impl HttpListener {
    pub fn start<Mounted>(
        address: &str,
        mount: impl FnOnce(&tokio::runtime::Handle, SocketAddr) -> anyhow::Result<(Router, Mounted)>,
    ) -> anyhow::Result<(Self, Mounted)> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(WORKER_THREADS)
            .thread_name("server-http")
            .enable_all()
            .build()
            .context("Cannot start the HTTP runtime")?;
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind(address))
            .with_context(|| format!("Cannot listen for HTTP on {address}"))?;
        let bound = listener.local_addr()?;
        let (router, mounted) = mount(runtime.handle(), bound)?;
        let (shutdown, shutdown_requested) = oneshot::channel::<()>();
        runtime.spawn(async move {
            let http_server = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = shutdown_requested.await;
            });
            if let Err(error) = http_server.await {
                tracing::error!(%error, "The HTTP server stopped");
            }
        });
        Ok((
            Self {
                runtime: Some(runtime),
                shutdown: Some(shutdown),
                address: bound,
            },
            mounted,
        ))
    }

    #[must_use]
    pub fn local_address(&self) -> SocketAddr {
        self.address
    }

    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "Only consuming close or Drop removes the runtime, so every borrowed listener still has one."
    )]
    pub fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.runtime
            .as_ref()
            .expect("the runtime lives until the listener closes")
            .handle()
            .clone()
    }

    pub fn close(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(SHUTDOWN_GRACE);
        }
    }
}

impl Drop for HttpListener {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn reject_while_shutting_down(
    State(server_state): State<Arc<ServerHttpState>>,
    request: Request,
    next: Next,
) -> Response {
    if server_state.is_shutting_down() {
        return (StatusCode::SERVICE_UNAVAILABLE, SHUTTING_DOWN).into_response();
    }
    next.run(request).await
}

fn router(server_state: Arc<ServerHttpState>) -> Router {
    let admission_routes = Router::new()
        .route("/commands", post(submit_command))
        .route("/group_commands", post(submit_group_command))
        .route("/operations/{id}/goal", post(update_stream_goal))
        .route("/operations/{id}/finish-stream", post(finish_stream))
        .route("/pose_previews", post(preview_poses))
        .route("/leases", post(acquire_lease))
        .route("/leases/renew", post(renew_lease))
        .route("/leases/revoke", post(revoke_lease))
        .route("/jobs/compile", post(super::job_http::compile_job))
        .route(
            "/jobs/compiled/import",
            post(super::job_http::import_compiled_job),
        )
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&server_state),
            reject_while_shutting_down,
        ));
    Router::new()
        .merge(admission_routes)
        .merge(super::history_http::routes(
            Arc::clone(&server_state.job_history),
            server_state.instance_id.clone(),
        ))
        .route("/health", get(|| async { Json(Health { status: "ok" }) }))
        .route(
            "/model/{arm}/{*asset}",
            get(super::model_assets::read_model_asset),
        )
        .route("/instance", get(server_instance))
        .route("/events", get(stream_events))
        .route("/run/events", post(record_run_event))
        .route("/run/spans", post(record_run_spans))
        .route("/operations/{id}/cancel", post(cancel_operation))
        .route("/traces", get(list_traces))
        .route("/traces/{id}", get(download_trace))
        .route("/leases/release", post(release_lease))
        .route("/leases/camera", post(report_lease_camera))
        .route("/arms/{arm}/stop", post(stop_leased_arm))
        .route("/jobs", post(super::job_http::execute_source))
        .route("/jobs/continue", post(super::job_http::continue_execution))
        .route(
            "/jobs/compiled/run",
            post(super::job_http::run_compiled_job),
        )
        .route(
            "/jobs/compiled/{id}",
            get(super::job_http::inspect_compiled_job),
        )
        .route("/job-runs/{id}/cancel", post(cancel_job_run))
        .route("/state", get(read_state))
        .route("/robot", get(describe_robot))
        .route("/job-runs/latest", get(read_latest_job_run))
        .route("/job-runs/{id}", get(read_job_run))
        .route("/job-runs/{id}/trace", get(read_execution_trace))
        .route("/job-runs/{id}/completion", get(wait_job_run_completion))
        .route("/job-runs/{id}/images", get(read_job_camera_history))
        .route(
            "/job-runs/{server_instance_id}/{id}",
            get(read_instance_job_run),
        )
        .route(
            "/job-runs/{server_instance_id}/{id}/cancel",
            post(cancel_instance_job_run),
        )
        .route(
            "/job-runs/{server_instance_id}/{id}/completion",
            get(wait_instance_job_run_completion),
        )
        .route("/operations/{id}", get(read_operation))
        .route("/operations/{id}/completion", post(wait_operation))
        .with_state(server_state)
}

fn arms_not_set_up() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "The arms are not set up yet",
    )
        .into_response()
}

async fn read_state(State(server_state): State<Arc<ServerHttpState>>) -> Response {
    let Some(arms) = server_state.arms() else {
        return arms_not_set_up();
    };
    match crate::server_api::state::server_state(arms).await {
        Some(state) => Json(state).into_response(),
        None => arms_not_set_up(),
    }
}

async fn describe_robot(State(server_state): State<Arc<ServerHttpState>>) -> Response {
    use hebbian_contracts::{RobotArmCapabilities, RobotDescription};
    let Some(links) = server_state.arms() else {
        return arms_not_set_up();
    };
    let Some(first_arm) = links.values().next() else {
        return arms_not_set_up();
    };
    let targets = match server_state.compilation_targets() {
        Ok(targets) => targets,
        Err(error) => return (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
    };
    let arms = targets
        .iter()
        .map(|(arm, target)| {
            (
                arm.clone(),
                RobotArmCapabilities {
                    joint_names: links[arm].config().server_joint_names().to_vec(),
                    joint_count: target.joint_count,
                    supports_joint_moves: target.supports_joints,
                    supports_pose_moves: target.supports_pose,
                    has_gripper: target.has_gripper,
                },
            )
        })
        .collect();
    let configured = first_arm.config().server.as_ref();
    let cameras = match server_state.camera_inventory.get() {
        Some(inventory) => inventory().await,
        None => None,
    };
    Json(RobotDescription {
        robot: configured.map(|server| server.robot.clone()),
        description: configured.map(|server| server.description.clone()),
        arms,
        cameras,
    })
    .into_response()
}

async fn read_latest_job_run(State(server_state): State<Arc<ServerHttpState>>) -> Response {
    match server_state.admission.latest_job_run().await {
        Ok(current) => Json(current).into_response(),
        Err(error) => admission_unavailable(error).into_response(),
    }
}

#[derive(Deserialize)]
struct InstanceJobRunPath {
    server_instance_id: uuid::Uuid,
    id: String,
}

impl InstanceJobRunPath {
    fn resolve(self, state: &ServerHttpState) -> Result<String, (StatusCode, String)> {
        state.require_server_instance(&self.server_instance_id.to_string())?;
        OperationId::parse(&self.id)
            .map(OperationId::canonical_string)
            .ok_or((
                StatusCode::BAD_REQUEST,
                "Expected a UUID v4 job ID".to_owned(),
            ))
    }
}

async fn read_job_run(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    read_job_run_by_id(&server_state, server_state.job_run_id(id)).await
}

async fn read_instance_job_run(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(job_path): UrlPath<InstanceJobRunPath>,
) -> Response {
    read_job_run_by_id(&server_state, job_path.resolve(&server_state)).await
}

async fn read_job_run_by_id(
    server_state: &ServerHttpState,
    id: Result<String, (StatusCode, String)>,
) -> Response {
    let id = match id {
        Ok(id) => id,
        Err(error) => return error.into_response(),
    };
    match server_state.admission.find_job_run(id.clone()).await {
        Ok(Some(job_run)) => Json(job_run).into_response(),
        Ok(None) => {
            let Some(history) = server_state.job_history.get() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            match history
                .inspect_run(id, server_state.instance_id.clone())
                .await
            {
                Ok(Some(run)) => Json(run).into_response(),
                Ok(None) => StatusCode::NOT_FOUND.into_response(),
                Err(error) => {
                    tracing::error!(%error, "Cannot read job history");
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
            }
        }
        Err(error) => admission_unavailable(error).into_response(),
    }
}

async fn read_job_camera_history(
    State(server): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(server.jobs.camera_history(&id).await),
    )
}

async fn read_execution_trace(
    State(server): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let Some(history) = server.job_history.get() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match history
        .execution_trace(id, server.instance_id.clone())
        .await
    {
        Ok(Some(job)) => Json(job).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(%error, "Cannot read saved job");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

async fn wait_job_run_completion(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    wait_job_run_completion_by_id(&server_state, server_state.job_run_id(id)?).await
}

async fn wait_instance_job_run_completion(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(job_path): UrlPath<InstanceJobRunPath>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    wait_job_run_completion_by_id(&server_state, job_path.resolve(&server_state)?).await
}

async fn wait_job_run_completion_by_id(
    server_state: &ServerHttpState,
    id: String,
) -> Result<impl IntoResponse + use<>, (StatusCode, String)> {
    let id = OperationId::parse(&id);
    let mut progress = server_state
        .admission
        .subscribe_job_completion(id)
        .await
        .map_err(admission_unavailable)?
        .ok_or((StatusCode::NOT_FOUND, "Job is not retained".to_owned()))?;
    let outcome = tokio::time::timeout(
        OPERATION_WAIT,
        progress.wait_for(|record| {
            !matches!(record.phase, hebbian_contracts::JobRunPhase::Running { .. })
        }),
    )
    .await;
    let record = match outcome {
        Ok(Ok(record)) => Some(record.clone()),
        Ok(Err(_)) => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "Job progress is unavailable".to_owned(),
            ));
        }
        Err(_) => None,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(record)))
}

async fn read_operation(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<hebbian_contracts::OperationStatus>, (StatusCode, String)> {
    let operation_id = parse_operation_id(&id)?;
    server_state
        .admission
        .operation_status(operation_id)
        .await
        .map_err(admission_unavailable)?
        .map(Json)
        .ok_or((
            StatusCode::NOT_FOUND,
            format!("Operation {id} is not retained"),
        ))
}

async fn wait_operation(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
    Json(instance): Json<hebbian_contracts::ServerInstance>,
) -> Result<Json<Option<hebbian_contracts::OperationCompletion>>, (StatusCode, String)> {
    server_state.require_server_instance(&instance.id)?;
    let operation_id = parse_operation_id(&id)?;
    let operation_completion = server_state
        .admission
        .operation_completion(operation_id)
        .await
        .map_err(admission_unavailable)?;
    let completion = tokio::time::timeout(OPERATION_WAIT, async {
        let outcome = operation_completion.await.ok_or((
            StatusCode::NOT_FOUND,
            format!("Operation {id} is not retained"),
        ))?;
        let records = match outcome {
            TerminalMotion::Finished(records) => records,
            TerminalMotion::Refused { detail, .. } => return Err((StatusCode::CONFLICT, detail)),
            TerminalMotion::CancelledBeforeAdmission => {
                return Err((
                    StatusCode::CONFLICT,
                    "Operation was cancelled before admission".to_owned(),
                ));
            }
            TerminalMotion::OutcomeUnknown(detail) => {
                return Err((StatusCode::INTERNAL_SERVER_ERROR, detail.to_string()));
            }
        };
        let sequence = server_state.state_reflecting(&records).await.ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "Server state is unavailable".to_owned(),
        ))?;
        Ok(hebbian_contracts::OperationCompletion {
            records,
            state_sequence: sequence.to_string(),
        })
    })
    .await;
    match completion {
        Ok(result) => result.map(|completion| Json(Some(completion))),
        Err(_) => Ok(Json(None)),
    }
}

async fn preview_poses(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(request): Json<hebbian_contracts::PosePreviewBatchRequest>,
) -> Result<Json<hebbian_contracts::PosePreviewBatchResponse>, (StatusCode, String)> {
    execute_pose_previews(server_state, request)
        .await
        .map(Json)
        .map_err(|error| {
            let status = match error {
                PosePreviewBatchError::Empty | PosePreviewBatchError::InvalidIdentifiers => {
                    StatusCode::BAD_REQUEST
                }
                PosePreviewBatchError::ServerUnavailable => StatusCode::SERVICE_UNAVAILABLE,
                PosePreviewBatchError::WorkerFailed => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, error.to_string())
        })
}

#[derive(Debug)]
pub(crate) enum PosePreviewBatchError {
    Empty,
    InvalidIdentifiers,
    ServerUnavailable,
    WorkerFailed,
}

impl std::fmt::Display for PosePreviewBatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "Provide at least one pose",
            Self::InvalidIdentifiers => "Pose identifiers must be unique UUID v4 values",
            Self::ServerUnavailable => "Robot arms are not ready",
            Self::WorkerFailed => "Pose preview worker failed",
        })
    }
}

async fn cancel_job_run(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    cancel_job_run_by_id(&server_state, server_state.job_run_id(id)?).await
}

async fn cancel_instance_job_run(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(job_path): UrlPath<InstanceJobRunPath>,
) -> Result<StatusCode, (StatusCode, String)> {
    cancel_job_run_by_id(&server_state, job_path.resolve(&server_state)?).await
}

async fn cancel_job_run_by_id(
    server_state: &ServerHttpState,
    id: String,
) -> Result<StatusCode, (StatusCode, String)> {
    if server_state
        .admission
        .cancel_job_run(id)
        .await
        .map_err(admission_unavailable)?
    {
        Ok(axum::http::StatusCode::NO_CONTENT)
    } else {
        Err((
            axum::http::StatusCode::NOT_FOUND,
            "Job not found".to_owned(),
        ))
    }
}

async fn report_lease_camera(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(input): Json<hebbian_contracts::LeaseCameraReport>,
) -> Result<axum::http::StatusCode, (axum::http::StatusCode, String)> {
    use crate::lease::CameraReportRefusal;

    let link = lease_link(&server_state)?.clone();
    let camera = input.camera.clone();
    match server_state
        .admission
        .report_lease_camera(link, input)
        .await
        .map_err(admission_unavailable)?
    {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(CameraReportRefusal::LeaseLost) => Err((
            StatusCode::FORBIDDEN,
            "This token does not hold the lease".to_owned(),
        )),
        Err(CameraReportRefusal::CameraNotRequired) => Err((
            StatusCode::CONFLICT,
            format!("The lease does not require camera {camera}"),
        )),
    }
}

async fn stop_leased_arm(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(arm): UrlPath<String>,
    Json(input): Json<hebbian_contracts::LeaseToken>,
) -> Result<StatusCode, (StatusCode, String)> {
    let link = server_state
        .arms()
        .ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "Robot arms are not ready".to_owned(),
        ))?
        .get(&arm)
        .ok_or((StatusCode::NOT_FOUND, "Unknown arm".to_owned()))?;
    leased_stop_response(
        stop_leased_arms([link], &input.lease_token),
        StatusCode::FORBIDDEN,
    )
}

fn stop_leased_arms<'a>(
    links: impl IntoIterator<Item = &'a LinkHandle>,
    lease_token: &str,
) -> LeasedStopOutcome {
    let mut outcome = LeasedStopOutcome::Submitted;
    for link in links {
        match link.stop_if_leased(Some(lease_token)) {
            LeasedStopOutcome::Submitted => {}
            LeasedStopOutcome::LeaseLost => return LeasedStopOutcome::LeaseLost,
            LeasedStopOutcome::Unavailable => outcome = LeasedStopOutcome::Unavailable,
        }
    }
    outcome
}

fn leased_stop_response(
    outcome: LeasedStopOutcome,
    lease_lost_status: StatusCode,
) -> Result<StatusCode, (StatusCode, String)> {
    match outcome {
        LeasedStopOutcome::Submitted => Ok(StatusCode::NO_CONTENT),
        LeasedStopOutcome::LeaseLost => Err((lease_lost_status, "Lease lost".to_owned())),
        LeasedStopOutcome::Unavailable => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "Stop could not be submitted".to_owned(),
        )),
    }
}

fn lease_link(server: &ServerHttpState) -> Result<&LinkHandle, (StatusCode, String)> {
    server.lease_link().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "Robot arms are not ready".to_owned(),
    ))
}

async fn release_lease(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(input): Json<hebbian_contracts::LeaseToken>,
) -> Result<axum::http::StatusCode, (axum::http::StatusCode, String)> {
    let link = lease_link(&server_state)?.clone();
    if command_service::release_lease(&server_state, link, input.lease_token)
        .await
        .map_err(admission_unavailable)?
    {
        Ok(axum::http::StatusCode::NO_CONTENT)
    } else {
        Err((
            axum::http::StatusCode::CONFLICT,
            "The lease has expired or is no longer held".to_owned(),
        ))
    }
}

async fn renew_lease(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(input): Json<hebbian_contracts::LeaseToken>,
) -> Result<axum::http::StatusCode, (axum::http::StatusCode, String)> {
    let started = std::time::Instant::now();
    let lease_id = crate::lease::lease_diagnostic_id(&input.lease_token);
    let arms = server_state
        .arms()
        .into_iter()
        .flat_map(|arms| arms.keys().map(String::as_str))
        .collect::<Vec<_>>();
    tracing::debug!(%lease_id, ?arms, "Lease renewal received");

    let renewal = async {
        let link = lease_link(&server_state)?.clone();
        if server_state
            .admission
            .renew_lease(link, input.lease_token)
            .await
            .map_err(admission_unavailable)?
        {
            Ok(StatusCode::NO_CONTENT)
        } else {
            Err((
                StatusCode::CONFLICT,
                "The lease has expired or is no longer held".to_owned(),
            ))
        }
    }
    .await;
    let status = renewal
        .as_ref()
        .map_or_else(|(status, _)| *status, |status| *status)
        .as_u16();
    let elapsed = started.elapsed();
    if renewal.is_err() || elapsed >= std::time::Duration::from_secs(1) {
        tracing::warn!(%lease_id, ?arms, status, elapsed_ms = %elapsed.as_millis(), "Lease renewal failed or was slow");
    } else {
        tracing::debug!(%lease_id, ?arms, status, elapsed_ms = %elapsed.as_millis(), "Lease renewal completed");
    }
    renewal
}

async fn cancel_operation(
    State(server): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
    Json(input): Json<hebbian_contracts::CommandCancellationRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let id = parse_operation_id(&id)?;
    server.require_server_instance(&input.server_instance_id)?;
    command_service::cancel_operation(server, id, input.lease_token)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(cancellation_failure_response)
}

fn cancellation_failure_response(failure: CancellationFailure) -> (StatusCode, String) {
    let (status, detail) = match failure {
        CancellationFailure::ArmsUnavailable => {
            (StatusCode::SERVICE_UNAVAILABLE, "Robot arms are not ready")
        }
        CancellationFailure::AdmissionUnavailable(error) => return admission_unavailable(error),
        CancellationFailure::LeaseLost => (StatusCode::CONFLICT, "Lease lost"),
        CancellationFailure::Expired => {
            (StatusCode::GONE, "Operation outcome is no longer retained")
        }
        CancellationFailure::WrongLease => {
            (StatusCode::CONFLICT, "Operation belongs to another lease")
        }
        CancellationFailure::AdmissionOutcomeLost => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Command outcome is unknown",
        ),
        CancellationFailure::CommandOutcome(error) => {
            return (StatusCode::SERVICE_UNAVAILABLE, error.to_string());
        }
        CancellationFailure::StopUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Stop could not be submitted",
        ),
        CancellationFailure::WorkerOutcomeLost => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Cancellation outcome is unknown",
        ),
    };
    (status, detail.to_owned())
}

fn admission_unavailable(_: AdmissionClosed) -> (StatusCode, String) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Server admission is unavailable".to_owned(),
    )
}

fn submission_failure_response(failure: SubmissionFailure) -> (StatusCode, String) {
    let (status, detail) = match failure {
        SubmissionFailure::ArmsUnavailable => {
            (StatusCode::SERVICE_UNAVAILABLE, "Robot arms are not ready")
        }
        SubmissionFailure::AdmissionUnavailable(error) => return admission_unavailable(error),
        SubmissionFailure::Conflict => (
            StatusCode::CONFLICT,
            "Request ID already used for a different command",
        ),
        SubmissionFailure::Expired => (StatusCode::GONE, "Request outcome is no longer retained"),
        SubmissionFailure::Full => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many command submissions are still in flight",
        ),
        SubmissionFailure::OutcomeLost => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Command outcome is unknown",
        ),
        SubmissionFailure::CommandOutcome(error) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        }
    };
    (status, detail.to_owned())
}

async fn submit_command(
    State(server): State<Arc<ServerHttpState>>,
    Json(input): Json<hebbian_contracts::CommandSubmissionRequest>,
) -> Result<Json<hebbian_contracts::CommandAnswer>, (StatusCode, String)> {
    server.require_server_instance(&input.server_instance_id)?;
    let id = parse_operation_id(&input.operation_id)?;
    command_service::submit_command(server, id, input)
        .await
        .map(Json)
        .map_err(submission_failure_response)
}

async fn submit_group_command(
    State(server): State<Arc<ServerHttpState>>,
    Json(input): Json<hebbian_contracts::GroupCommandSubmissionRequest>,
) -> Result<Json<hebbian_contracts::CommandAnswer>, (StatusCode, String)> {
    server.require_server_instance(&input.server_instance_id)?;
    let id = parse_operation_id(&input.operation_id)?;
    command_service::submit_group_command(server, id, input)
        .await
        .map(Json)
        .map_err(submission_failure_response)
}

async fn update_stream_goal(
    State(server): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
    Json(input): Json<hebbian_contracts::StreamGoalUpdateRequest>,
) -> Result<Json<hebbian_contracts::CommandAnswer>, (StatusCode, String)> {
    server.require_server_instance(&input.server_instance_id)?;
    let id = parse_operation_id(&id)?;
    command_service::update_stream_goal(&server, id, input)
        .await
        .map(Json)
        .map_err(|failure| (StatusCode::SERVICE_UNAVAILABLE, failure.to_string()))
}

async fn finish_stream(
    State(server): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
    Json(input): Json<hebbian_contracts::FinishStreamRequest>,
) -> Result<Json<hebbian_contracts::CommandAnswer>, (StatusCode, String)> {
    server.require_server_instance(&input.server_instance_id)?;
    let id = parse_operation_id(&id)?;
    command_service::finish_stream(&server, id, input)
        .await
        .map(Json)
        .map_err(|failure| (StatusCode::SERVICE_UNAVAILABLE, failure.to_string()))
}

async fn record_run_event(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(event): Json<hebbian_contracts::RunEvent>,
) -> axum::http::StatusCode {
    server_state.record_run_event(event);
    axum::http::StatusCode::NO_CONTENT
}

async fn record_run_spans(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(request): Json<hebbian_contracts::RunSpansRequest>,
) -> axum::http::StatusCode {
    server_state.record_run_spans(request.spans);
    axum::http::StatusCode::NO_CONTENT
}

fn parse_event_cursor(
    headers: &axum::http::HeaderMap,
) -> Result<Option<(String, u64)>, (StatusCode, String)> {
    headers
        .get("last-event-id")
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.rsplit_once(':'))
                .and_then(|(instance, sequence)| {
                    sequence
                        .parse::<u64>()
                        .ok()
                        .map(|sequence| (instance.to_owned(), sequence))
                })
        })
        .map_or(Ok(None), |parsed| {
            parsed.map(Some).ok_or((
                axum::http::StatusCode::BAD_REQUEST,
                "Invalid event cursor".to_owned(),
            ))
        })
}

fn encode_server_event(
    instance_id: &str,
    event: &super::events::ServerEvent,
) -> Result<axum::response::sse::Event, axum::Error> {
    axum::response::sse::Event::default()
        .event("server")
        .id(format!("{instance_id}:{}", event.sequence))
        .json_data(event.payload.as_ref())
}

const RUN_CURSOR_HEADER: &str = "x-rua-run-cursor";

enum RunReplayStart {
    Latest,
    Resume(u64),
    Restarted,
}

fn parse_run_cursor(
    cursor: Option<&axum::http::HeaderValue>,
    server_instance: &str,
) -> Result<RunReplayStart, (StatusCode, String)> {
    let Some(cursor) = cursor else {
        return Ok(RunReplayStart::Latest);
    };
    let invalid = || (StatusCode::BAD_REQUEST, "Invalid run cursor".to_owned());
    let value = cursor.to_str().map_err(|_| invalid())?;
    if value == "latest" {
        return Ok(RunReplayStart::Latest);
    }
    let (instance, sequence) = value.rsplit_once(':').unwrap_or(("", value));
    let sequence = sequence.parse::<u64>().map_err(|_| invalid())?;
    Ok(if instance.is_empty() || instance == server_instance {
        RunReplayStart::Resume(sequence)
    } else {
        RunReplayStart::Restarted
    })
}

type EventSender = tokio::sync::mpsc::Sender<Result<axum::response::sse::Event, axum::Error>>;

async fn forward_state_events(
    sender: &EventSender,
    instance: &str,
    mut updates: tokio::sync::broadcast::Receiver<super::events::ServerEvent>,
) {
    use axum::response::sse::Event;
    loop {
        match updates.recv().await {
            Ok(event) => {
                if sender
                    .send(encode_server_event(instance, &event))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                let _ = sender
                    .send(Ok(Event::default()
                        .event("resync_required")
                        .data("Event stream fell behind")))
                    .await;
                return;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn forward_run_events(
    sender: &EventSender,
    server: &ServerHttpState,
    mut changes: tokio::sync::watch::Receiver<()>,
    start: RunReplayStart,
    window: super::RunReplayWindow,
) {
    use axum::response::sse::Event;
    let mut sequence = match start {
        RunReplayStart::Resume(sequence) => sequence,
        RunReplayStart::Latest | RunReplayStart::Restarted => window.newest,
    };
    if matches!(start, RunReplayStart::Restarted)
        && sender
            .send(
                Event::default()
                    .event("run")
                    .json_data(ServerMessage::RunResync {
                        oldest_retained: window.oldest_retained,
                        newest: window.newest,
                    }),
            )
            .await
            .is_err()
    {
        return;
    }
    let mut revision = None;
    loop {
        changes.borrow_and_update();
        let batch = server.run_updates(&mut sequence, &mut revision);
        let messages = batch.records.into_iter().chain(
            batch
                .snapshot
                .map(|run| ServerMessage::Run { run: Box::new(run) }),
        );
        for message in messages {
            if sender
                .send(Event::default().event("run").json_data(message))
                .await
                .is_err()
            {
                return;
            }
        }
        if changes.changed().await.is_err() {
            return;
        }
    }
}

async fn stream_events(
    State(server_state): State<Arc<ServerHttpState>>,
    headers: axum::http::HeaderMap,
) -> Result<impl axum::response::IntoResponse, (axum::http::StatusCode, String)> {
    use crate::server_api::events::EventSubscription;
    use axum::response::IntoResponse;
    use axum::response::sse::Event;
    let cursor = parse_event_cursor(&headers)?;
    let run_start = parse_run_cursor(headers.get(RUN_CURSOR_HEADER), &server_state.instance_id)?;
    let run_changes = server_state.subscribe_run();
    let run_window = server_state.run_replay_window();
    let replay = cursor.and_then(|(instance, sequence)| {
        if instance != server_state.instance_id {
            return None;
        }
        match server_state.subscribe_after(sequence) {
            EventSubscription::Replay { events, updates } => Some((events, updates)),
            EventSubscription::ResyncRequired => None,
        }
    });
    let (initial, updates) = if let Some((events, updates)) = replay {
        let initial = events
            .iter()
            .map(|event| encode_server_event(&server_state.instance_id, event))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
        (initial, updates)
    } else {
        let SnapshotSubscription {
            sequence,
            items,
            updates,
        } = server_state.subscribe_with_snapshot().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Server snapshot is not ready".to_owned(),
            )
        })?;
        let event = Event::default()
            .event("snapshot")
            .id(format!("{}:{sequence}", server_state.instance_id))
            .json_data(hebbian_contracts::ServerEventSnapshot {
                server_instance_id: server_state.instance_id.clone(),
                sequence,
                run_sequence: run_window.newest,
                items: items.iter().map(AsRef::as_ref).collect(),
            })
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
        (vec![event], updates)
    };
    let (sender, receiver) = tokio::sync::mpsc::channel(64);
    let server_instance = axum::http::HeaderValue::from_str(&server_state.instance_id)
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    tokio::spawn(async move {
        for event in initial {
            if sender.send(Ok(event)).await.is_err() {
                return;
            }
        }
        tokio::select! {
            () = sender.closed() => {}
            () = forward_state_events(&sender, &server_state.instance_id, updates) => {}
            () = forward_run_events(&sender, &server_state, run_changes, run_start, run_window) => {}
        }
    });
    let mut response =
        axum::response::sse::Sse::new(tokio_stream::wrappers::ReceiverStream::new(receiver))
            .keep_alive(axum::response::sse::KeepAlive::default())
            .into_response();
    response
        .headers_mut()
        .insert(RUN_CURSOR_HEADER, server_instance);
    Ok(response)
}

async fn server_instance(
    State(server_state): State<Arc<ServerHttpState>>,
) -> Json<hebbian_contracts::ServerInstance> {
    Json(hebbian_contracts::ServerInstance {
        id: server_state.instance_id.clone(),
        supports_operation_completion: Some(true),
    })
}

async fn acquire_lease(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(input): Json<hebbian_contracts::LeaseAcquireRequest>,
) -> Result<Response, (StatusCode, String)> {
    let id = server_state.validate_submission_id(&input.server_instance_id, &input.request_id)?;
    let links = server_state
        .arms()
        .ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "Robot arms are not ready".to_owned(),
        ))?
        .values()
        .cloned()
        .collect::<Vec<_>>();
    let link = links.first().cloned().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "Robot arms are not ready".to_owned(),
    ))?;
    let reservation = server_state.lease_submissions.reserve(id, input.clone());
    let outcome = run_lease_request(reservation, move |completion| {
        tokio::task::spawn_blocking(move || {
            let result = (|| {
                if input.request.holder == hebbian_contracts::LeaseHolder::Manual {
                    super::interlocks::manual_control_ready_without_waiting(&links).map_err(
                        |detail| hebbian_contracts::LeaseRefusal::Denied {
                            reason: hebbian_contracts::RejectionReason::ArmBusy,
                            detail,
                        },
                    )?;
                }
                let mode = if input.take {
                    crate::lease::AcquireMode::Takeover
                } else {
                    crate::lease::AcquireMode::WaitOrFail
                };
                link.acquire_lease(input.request, mode)
                    .map_err(lease_refusal)
            })();
            completion.publish(result);
        });
    })
    .await?;
    Ok(match outcome {
        Ok(grant) => Json(grant).into_response(),
        Err(refusal) => lease_refusal_response(refusal),
    })
}

async fn revoke_lease(
    State(server_state): State<Arc<ServerHttpState>>,
    Json(input): Json<hebbian_contracts::LeaseRevokeRequest>,
) -> Result<Response, (StatusCode, String)> {
    let id = server_state.validate_submission_id(&input.server_instance_id, &input.request_id)?;
    let link = lease_link(&server_state)?.clone();
    let reservation = server_state.lease_revocations.reserve(id, input);
    let outcome = run_lease_request(reservation, move |completion| {
        tokio::spawn(async move {
            let result = command_service::revoke_current_lease(&server_state, link).await;
            completion.publish(result);
        });
    })
    .await?;
    Ok(match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(refusal) => lease_refusal_response(refusal),
    })
}

async fn run_lease_request<Reply: Clone>(
    reservation: RequestReservation<Reply, hebbian_contracts::LeaseRefusal>,
    start: impl FnOnce(SubmissionCompletion<Reply, hebbian_contracts::LeaseRefusal>),
) -> Result<Result<Reply, hebbian_contracts::LeaseRefusal>, (StatusCode, String)> {
    let response = match reservation {
        RequestReservation::Conflict => {
            return Ok(Err(hebbian_contracts::LeaseRefusal::Denied {
                reason: hebbian_contracts::RejectionReason::Malformed,
                detail: "Request ID already used for a different lease request".to_owned(),
            }));
        }
        RequestReservation::Expired => {
            return Err((
                StatusCode::GONE,
                "Lease request outcome is no longer retained".to_owned(),
            ));
        }
        RequestReservation::Full => {
            return Ok(Err(lease_unavailable(
                "Too many lease requests are still in flight".to_owned(),
            )));
        }
        RequestReservation::Existing(response) => response,
        RequestReservation::New(sender) => SubmissionCompletion::start(
            sender,
            lease_unavailable("Lease worker failed; outcome is unknown".to_owned()),
            start,
        ),
    };
    wait_for_outcome(response).await.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Lease outcome is unknown".to_owned(),
        )
    })
}

fn lease_refusal_response(refusal: hebbian_contracts::LeaseRefusal) -> Response {
    let status = match refusal {
        hebbian_contracts::LeaseRefusal::Held { .. }
        | hebbian_contracts::LeaseRefusal::Denied { .. } => StatusCode::CONFLICT,
        hebbian_contracts::LeaseRefusal::Unavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, Json(refusal)).into_response()
}

pub(crate) async fn execute_pose_previews(
    server_state: Arc<ServerHttpState>,
    request: hebbian_contracts::PosePreviewBatchRequest,
) -> Result<hebbian_contracts::PosePreviewBatchResponse, PosePreviewBatchError> {
    let mut identifiers = std::collections::HashSet::new();
    if request.poses.is_empty() {
        return Err(PosePreviewBatchError::Empty);
    }
    for candidate in &request.poses {
        let identifier = uuid::Uuid::parse_str(&candidate.id)
            .map_err(|_| PosePreviewBatchError::InvalidIdentifiers)?;
        if identifier.get_version_num() != 4
            || identifier.get_variant() != uuid::Variant::RFC4122
            || !identifiers.insert(identifier)
        {
            return Err(PosePreviewBatchError::InvalidIdentifiers);
        }
    }
    let arms = server_state
        .arms()
        .ok_or(PosePreviewBatchError::ServerUnavailable)?
        .clone();
    let mut pending = request.poses.into_iter().enumerate();
    let mut workers = tokio::task::JoinSet::new();
    let mut results = Vec::new();
    loop {
        while workers.len() < PREVIEW_WORKERS {
            let Some((index, candidate)) = pending.next() else {
                break;
            };
            let arms = arms.clone();
            let arm = request.arm.clone();
            workers.spawn_blocking(move || {
                let answer =
                    crate::server_api::commands::preview_answer(&arms, &arm, &candidate.pose);
                (
                    index,
                    hebbian_contracts::PosePreviewCandidateResult {
                        id: candidate.id,
                        label: candidate.label,
                        answer,
                    },
                )
            });
        }
        let Some(result) = workers.join_next().await else {
            break;
        };
        results.push(result.map_err(|_| PosePreviewBatchError::WorkerFailed)?);
    }
    results.sort_unstable_by_key(|(index, _)| *index);
    Ok(hebbian_contracts::PosePreviewBatchResponse {
        results: results.into_iter().map(|(_, result)| result).collect(),
    })
}

fn trace_files(directories: &[PathBuf]) -> Vec<(TraceFile, PathBuf)> {
    let mut files = Vec::new();
    let mut visited_directories = BTreeSet::new();
    for directory in directories {
        let Ok(directory) = directory.canonicalize() else {
            continue;
        };
        if !visited_directories.insert(directory.clone()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Some(name) = visible_trace_name(&name) else {
                continue;
            };
            let modified_unix_seconds = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0.0, |since| since.as_secs_f64());
            let path = entry.path();
            // WHY: The canonical path distinguishes arms and keeps IDs stable across restarts.
            let id = format!(
                "{:x}",
                Sha256::digest(directory.join(name).as_os_str().as_encoded_bytes())
            );
            files.push((
                TraceFile {
                    id,
                    name: name.to_owned(),
                    size_bytes: metadata.len(),
                    modified_unix_seconds,
                },
                path,
            ));
        }
    }
    files.sort_by(|left, right| {
        right
            .0
            .modified_unix_seconds
            .total_cmp(&left.0.modified_unix_seconds)
    });
    files
}

fn visible_trace_name(name: &str) -> Option<&str> {
    if let Some(hidden) = name.strip_prefix('.') {
        let pending = hidden.strip_suffix(".partial")?;
        let timestamp = pending
            .strip_prefix("controller-")?
            .strip_suffix("-trace.jsonl")?;
        (!timestamp.is_empty() && timestamp.bytes().all(|byte| byte.is_ascii_digit()))
            .then_some(pending)
    } else {
        Some(name)
    }
}

async fn list_traces(State(server_state): State<Arc<ServerHttpState>>) -> Response {
    let directories = server_state.trace_directories.clone();
    let Ok(files) = tokio::task::spawn_blocking(move || trace_files(&directories)).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut traces: Vec<_> = files.into_iter().map(|(file, _)| file).collect();
    if let Some(archive) = server_state.trace_archive.get() {
        match archive.files().await {
            Ok(archived) => traces.extend(archived),
            Err(error) => tracing::warn!(%error, "Cannot list archived controller traces"),
        }
        traces.sort_by(|left, right| {
            right
                .modified_unix_seconds
                .total_cmp(&left.modified_unix_seconds)
        });
    }
    Json(traces).into_response()
}

// INVARIANT: Resolve IDs only against the configured trace directory listing.
fn find_trace(directories: &[PathBuf], id: &str) -> Option<(TraceFile, PathBuf)> {
    trace_files(directories)
        .into_iter()
        .find(|(file, _)| file.id == id)
}

async fn download_trace(
    State(server_state): State<Arc<ServerHttpState>>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if id.starts_with("archive-")
        && let Some(archive) = server_state.trace_archive.get()
    {
        let result = match archive.download(&id).await {
            Ok(result) => result,
            Err(recordings::Error::NotFound) => return StatusCode::NOT_FOUND.into_response(),
            Err(error) => {
                tracing::warn!(%error, "Cannot read archived controller trace");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        let compressed = GzipEncoder::new(tokio_util::io::StreamReader::new(
            recordings::archive_read_stream(result),
        ));
        return (
            [
                (header::CONTENT_TYPE, "application/gzip".to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{id}.jsonl.gz\""),
                ),
            ],
            Body::from_stream(ReaderStream::new(compressed)),
        )
            .into_response();
    }
    let directories = server_state.trace_directories.clone();
    let lookup_id = id.clone();
    let Ok(Some((trace, path))) =
        tokio::task::spawn_blocking(move || find_trace(&directories, &lookup_id)).await
    else {
        return (StatusCode::NOT_FOUND, format!("No trace with ID {id}")).into_response();
    };
    let name = trace.name;
    let opened = match tokio::fs::File::open(&path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tokio::fs::File::open(path.with_file_name(&name)).await
        }
        opened => opened,
    };
    match opened {
        Ok(file) => {
            let compressed = GzipEncoder::new(BufReader::new(file));
            (
                [
                    (header::CONTENT_TYPE, "application/gzip".to_owned()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{name}.gz\""),
                    ),
                ],
                Body::from_stream(ReaderStream::new(compressed)),
            )
                .into_response()
        }
        Err(error) => (StatusCode::NOT_FOUND, error.to_string()).into_response(),
    }
}

pub fn controller_trace_directories<'a>(
    arms: impl ExactSizeIterator<Item = (&'a str, &'a crate::config::ControllerConfig)>,
) -> Vec<PathBuf> {
    let arm_count = arms.len();
    // WHY: Include traces from earlier single-arm runs in the base directory.
    let directories: Vec<_> = arms
        .flat_map(|(name, config)| {
            [
                PathBuf::from(&config.trace_directory),
                config.arm_trace_directory(name, arm_count),
            ]
        })
        .collect();
    trace_directories(directories.iter().map(PathBuf::as_path))
}

#[must_use]
pub fn trace_directories<'a>(directories: impl IntoIterator<Item = &'a Path>) -> Vec<PathBuf> {
    let mut distinct: Vec<PathBuf> = Vec::new();
    for directory in directories {
        if !distinct.iter().any(|known| known == directory) {
            distinct.push(directory.to_owned());
        }
    }
    distinct
}

#[cfg(test)]
mod event_stream_tests {
    use super::{HttpServer, ServerHttpState, ServerMessage, stream_events};
    use axum::extract::State;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use std::sync::Arc;

    fn ready_state() -> ServerMessage {
        ServerMessage::State {
            state: Box::new(hebbian_contracts::RobotState {
                robot: None,
                description: None,
                joint_names: vec![],
                surface_guard: None,
                jaw_closing_axis: hebbian_contracts::JawClosingAxis::X,
                max_joint_speed: 1.0,
                arms: vec![],
                lease: None,
            }),
        }
    }

    fn server() -> Arc<ServerHttpState> {
        Arc::new(ServerHttpState::new(
            &tokio::runtime::Handle::current(),
            Arc::default(),
            vec![],
            Arc::new(crate::server_api::telemetry::DiscardTelemetry),
        ))
    }

    async fn next_event(response: &mut reqwest::Response) -> String {
        let mut buffer = Vec::new();
        loop {
            let chunk = tokio::time::timeout(std::time::Duration::from_secs(2), response.chunk())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            buffer.extend_from_slice(&chunk);
            if buffer.windows(2).any(|window| window == b"\n\n") {
                return String::from_utf8(buffer).unwrap();
            }
        }
    }

    #[test]
    fn history_stream_refreshes_after_agent_events_are_durable() {
        let directory = tempfile::tempdir().unwrap();
        let server = HttpServer::start(
            "127.0.0.1:0",
            vec![],
            Arc::new(crate::server_api::telemetry::DiscardTelemetry),
            Arc::default(),
            |_, _| Ok(axum::Router::new()),
        )
        .unwrap();
        server
            .attach_job_history(&directory.path().join("history.sqlite3"), || None)
            .unwrap();
        let base = format!("http://{}", server.local_address());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let client = reqwest::Client::new();
            let mut stream = client
                .get(format!("{base}/history/changes"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert!(
                next_event(&mut stream)
                    .await
                    .contains("event: history-changed")
            );
            let event = serde_json::json!({
                "event_id": "event-1",
                "task_id": "task-1",
                "occurred_unix_nano": "1",
                "event": {"kind": "task_started", "description": "Inspect the workspace"},
            });
            assert_eq!(
                client
                    .post(format!("{base}/history/events"))
                    .header("content-type", "application/json")
                    .body(event.to_string())
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NO_CONTENT
            );
            assert!(
                next_event(&mut stream)
                    .await
                    .contains("event: history-changed")
            );
            let page = client
                .get(format!("{base}/history/tasks/task-1/events/0"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
            let page: serde_json::Value = serde_json::from_slice(&page).unwrap();
            assert_eq!(page["events"][0], event);
        });
    }

    #[test]
    fn http_stream_resumes_after_the_delivered_event() {
        let server = HttpServer::start(
            "127.0.0.1:0",
            vec![],
            Arc::new(crate::server_api::telemetry::DiscardTelemetry),
            Arc::default(),
            |_, _| Ok(axum::Router::new()),
        )
        .unwrap();
        server.scope.server_state.publish_event(ready_state());
        let url = format!("http://{}/events", server.local_address());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let client = reqwest::Client::new();
            let mut response = client
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let snapshot = next_event(&mut response).await;
            assert!(snapshot.contains("event: snapshot"));
            let cursor = snapshot
                .lines()
                .find_map(|line| line.strip_prefix("id: "))
                .unwrap();
            let cursor = cursor.to_owned();
            drop(response);
            server.scope.server_state.resync_arm("replayed".to_owned());
            let mut resumed = client
                .get(&url)
                .header("Last-Event-ID", cursor)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let replay = next_event(&mut resumed).await;
            assert!(replay.contains("event: server"));
            assert!(replay.contains("replayed"));
        });
    }

    #[tokio::test]
    async fn snapshot_recovery_requires_a_ready_server_state() {
        let server_state = server();
        let error = stream_events(State(Arc::clone(&server_state)), HeaderMap::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
        server_state.publish_event(ready_state());
        assert!(
            stream_events(State(Arc::clone(&server_state)), HeaderMap::new())
                .await
                .is_ok()
        );
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", HeaderValue::from_static("old-instance:1"));
        assert!(
            stream_events(State(Arc::clone(&server_state)), headers.clone())
                .await
                .is_ok()
        );
        server_state.invalidate_server_state();
        let error = stream_events(State(Arc::clone(&server_state)), HeaderMap::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
        let error = stream_events(State(server_state), headers)
            .await
            .err()
            .unwrap();
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
    }
}
